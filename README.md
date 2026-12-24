# tauri-connector

[![Crates.io](https://img.shields.io/crates/v/tauri-plugin-connector.svg)](https://crates.io/crates/tauri-plugin-connector)
[![License](https://img.shields.io/crates/l/tauri-plugin-connector.svg)](LICENSE)

Lets coding agents and developers look at and drive a running Tauri v2 desktop app: page snapshots, clicks and typing, screenshots, JavaScript, console logs, IPC calls and events.

- **A Tauri plugin** that you add to the app. It starts an MCP server and a WebSocket server together with the app.
- **A CLI**, `tauri-connector`, for the shell and for scripts.
- **A skill** that teaches Claude Code and other coding agents to use both.

The connector is a development tool. It listens on `127.0.0.1` only, but any program on the computer can use it to control the app. The setup below keeps it out of release builds.

## Quick start

If you work with a coding agent, install the [skill](#skill-for-coding-agents) and ask it to add the connector to your app. By hand:

### 1. Install the CLI

```bash
# macOS and Linux
brew install dickwu/tap/tauri-connector

# Any platform, with Rust
cargo install connector-cli connector-mcp-server --locked
```

### 2. Add the plugin to the app

In `src-tauri/Cargo.toml`, add these lines to the tables you already have. The plugin needs Tauri 2.13 or newer, which needs Rust 1.92 or newer.

```toml
[dependencies]
tauri-plugin-connector = { version = "0.18.0", optional = true }

[features]
dev-connector = ["dep:tauri-plugin-connector"]
```

In `src-tauri/src/lib.rs`:

```rust
pub fn run() {
    let builder = tauri::Builder::default();

    #[cfg(feature = "dev-connector")]
    let builder = builder.plugin(tauri_plugin_connector::init());

    builder
        .setup(|app| {
            #[cfg(feature = "dev-connector")]
            {
                use tauri::Manager;
                app.add_capability(include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/capabilities-dev/dev-connector.json"
                )))?;
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
```

Create `src-tauri/capabilities-dev/dev-connector.json`. It is not in `capabilities/`, because Tauri would then load it into release builds too:

```json
{
  "$schema": "../gen/schemas/desktop-schema.json",
  "identifier": "dev-connector",
  "description": "Development only: lets the page report to tauri-plugin-connector",
  "windows": ["*"],
  "permissions": ["connector:default"]
}
```

In `package.json`:

```json
{
  "scripts": {
    "tauri:dev": "tauri dev --features dev-connector"
  }
}
```

### 3. Tell your MCP client about it

In `.mcp.json`, in the project root. Without `"type": "http"` Claude Code skips the entry:

```json
{
  "mcpServers": {
    "tauri-connector": {
      "type": "http",
      "url": "http://127.0.0.1:9556/mcp"
    }
  }
}
```

### 4. Start the app and check

```bash
bun run tauri:dev           # or: npm run tauri:dev
tauri-connector doctor      # in another terminal; prints a Fix: line for each problem
tauri-connector snapshot -i
```

[skill/SETUP.md](skill/SETUP.md) has the details: apps that are also built for mobile, the older setup without a Cargo feature, fixed ports, several apps at once, the workflow token, and optional parts.

## Upgrade

Raise the version in the app's `Cargo.toml`, then run:

```bash
cargo update --manifest-path src-tauri/Cargo.toml -p tauri-plugin-connector -p connector-client --precise 0.18.0
```

Rebuild and restart the app. Update the CLI and the standalone MCP server too, with `brew update && brew upgrade tauri-connector` or the `cargo install` command above, and install the [skill](#skill-for-coding-agents) again. `tauri-connector update` replaces only the CLI, not the MCP server and not the plugin inside the app. What changed is in the [release notes](docs/release-notes/), what you may have to do in the [migration notes](docs/upgrade-migration.md), and a safe order of steps in the [upgrade guide](skill/references/upgrade-and-smoke.md).

## Skill for coding agents

```bash
npx skills add dickwu/tauri-connector
```

This installs the skill from [skills.sh](https://skills.sh) for Claude Code, Codex, Cursor, Gemini CLI and others: in the current project or, with `-g`, in your home folder. After an upgrade run the same command again. It replaces the old copy. To install the skill by hand:

```bash
mkdir -p ~/.claude/skills/tauri-connector
cp -r skill/SKILL.md skill/SETUP.md skill/scripts skill/references ~/.claude/skills/tauri-connector/
```

The CLI contains the same documents in the version that fits it: `tauri-connector skills list`, `tauri-connector skills get mcp-tools`.

| File | Content |
|---|---|
| [SKILL.md](skill/SKILL.md) | Which tool or command to use when, and the rules that prevent mistakes |
| [SETUP.md](skill/SETUP.md) | Adding the plugin to an app |
| [references/mcp-tools.md](skill/references/mcp-tools.md) | Every MCP tool with parameters, defaults and results |
| [references/cli-commands.md](skill/references/cli-commands.md) | Every CLI command, exit codes, Bun scripts |
| [references/troubleshooting.md](skill/references/troubleshooting.md) | Error codes, and symptoms with their fix |
| [references/snapshot-budget.md](skill/references/snapshot-budget.md) | Large pages, overlays and floating windows |
| [references/debug-playbook.md](skill/references/debug-playbook.md) | 11 debugging recipes |
| [references/code-review-playbook.md](skill/references/code-review-playbook.md) | 10 review recipes |
| [references/upgrade-and-smoke.md](skill/references/upgrade-and-smoke.md) | Upgrading the plugin in an app and testing it |
| [scripts/](skill/scripts) | Bun scripts for places without MCP and CLI |

## Use it

A snapshot shows the page as a text tree. Elements you can act on have a ref, which the other commands accept:

```
$ tauri-connector snapshot -i -s main
- main [component=OrdersPage]
  - heading "Orders" [level=1]
  - textbox "Search" [ref=e1]
  - combobox "Status" [ref=e2, component=StatusFilter, expanded]
    - listbox "Status options" [ref=e3, portal]
      - option "Open" [ref=e4, selected]
      - option "Closed" [ref=e5]
  - button "New order" [ref=e6]

$ tauri-connector fill @e1 "Smith"
$ tauri-connector click @e6
$ tauri-connector wait --text "Create order"
$ tauri-connector screenshot /tmp/order.png
$ tauri-connector logs -l error,warn -n 50
```

The MCP tools do the same: `webview_dom_snapshot()`, `webview_keyboard(action: "fill", selector: "@e1", text: "Smith")` and so on.

- The commands act inside the page, so your mouse stays free and the app need not be in front. A minimised or hidden window may stop answering; `tauri-connector windows focus` brings it back.
- An error says whether the command ran and whether it may have changed something. A command whose result is unknown is never sent twice.
- Large pages are cut to a budget of 4000 tokens. The rest is in files, and a search reads these too.

### Tools and commands

| What | MCP tool | CLI command |
|---|---|---|
| Page as a text tree with refs | `webview_dom_snapshot` | `snapshot -i` |
| Files of a large snapshot | | `snapshots list`, `snapshots read <id> [file]` |
| Search the text tree | `webview_search_snapshot` | |
| Find elements, or a text such as a message | `webview_find_element` | `find <what> -s css`, or `xpath`, `text`, `regex` |
| Page text from the app's memory | `get_cached_dom` | `dom` |
| Details of an element | `webview_get_styles` | `get styles`, or `text`, `html`, `value`, `attr`, `box`, `count` |
| Element marked with Alt+Shift+Click | `webview_get_pointed_element` | `pointed` |
| Let the user pick an element | `webview_select_element` | `select-element`; `picker start`, `get`, `cancel` |
| Run JavaScript | `webview_execute_js` | `eval <script>` |
| Mouse, checkboxes, lists, scrolling | `webview_interact` | `click`, `dblclick`, `hover`, `focus`, `check`, `uncheck`, `select`, `scroll`, `scrollintoview`, `drag` |
| Keyboard | `webview_keyboard` | `fill`, `type`, `press` |
| Find by role, name or label, and act | `webview_locator` | `locator` |
| Wait for a condition | `webview_wait_for` | `wait` |
| Act, wait and collect evidence | `webview_act_and_verify` | `act` |
| Screenshot | `webview_screenshot` | `screenshot [path]` |
| Saved screenshots | `artifact_list`, `artifact_read`, `artifact_compare`, `artifact_prune` | `artifacts list`, `show`, `compare`, `prune` |
| Windows | `manage_window` | `windows`, `windows focus`, `resize <width> <height>` |
| App, versions, windows | `ipc_get_backend_state` | `state` |
| Call a Tauri command | `ipc_execute_command` | `ipc exec <command> -a '<json>'` |
| Record IPC calls | `ipc_monitor`, `ipc_get_captured` | `ipc monitor`, `ipc captured`, `ipc unmonitor` |
| IPC recording for one client only | `ipc_capture`, `ipc_query` | `ipc capture start`, `status`, `stop`; `ipc query` |
| Tauri events | `ipc_listen`, `event_get_captured`, `ipc_emit_event` | `events listen`, `captured`, `stop`; `emit <event>` |
| Console | `read_logs`, `read_log_file`, `clear_logs` | `logs`, `clear <source>` |
| Uncaught errors, failed requests | `runtime_get_captured`, `runtime_clear` | `runtime`, `clear runtime` |
| Overview for debugging, time marks | `debug_snapshot`, `debug_mark` | `debug snapshot`, `debug mark` |
| Several calls at once | `batch_actions` | `batch <file>` |
| Known steps, run by the app | `workflow_run`, `workflow_get`, `workflow_cancel`, `workflow_resume`, `workflow_capabilities` | `workflow run`, `get`, `cancel`, `resume`, `capabilities` |
| Which app answers, and is it well | `app_identity`, `bridge_status`, `runtime_health` | `identity`, `bridge`, `runtime-health` |
| Windows that are locked after an unknown result | `resources` | `resources`, `resources release <id>` |
| Setup | `get_setup_instructions` | `doctor`, `skills`, `hook install`, `examples`, `update` |
| Running apps | `list_devices`; `driver_session` (standalone server only) | `status` |

The parameters are in [mcp-tools.md](skill/references/mcp-tools.md) and [cli-commands.md](skill/references/cli-commands.md).

### Application-owned workflows

If you know the steps in advance, send them as one spec. The app finds each element, acts, checks the condition of each step and stops if it does not hold. The run continues if the client disconnects, and you can read it later by its `runId`. Sending the same spec again does not run it twice: its `runKey` leads to the run that exists, even after a restart of the app. The app forgets the oldest keys only after more than 10,000 runs.

Workflows need a token that the app and the client share, with at least 32 bytes:

```bash
export TAURI_CONNECTOR_WORKFLOW_TOKEN="$(openssl rand -hex 32)"   # for the app and for the client
tauri-connector workflow capabilities
tauri-connector workflow run - --wait-ms 30000 <<'JSON'
{
  "schemaVersion": 1,
  "runKey": "bridge-check-001",
  "steps": [
    { "id": "bridge", "op": "tool", "tool": "bridge_status", "args": {} }
  ]
}
JSON
```

Once an app has a token, its identity, health, element picker, IPC capture sessions and screenshot options need it too. Workflows do not run on Windows yet, because their history needs private files that the plugin can only create on Unix.

- Format of a spec and of the report: [mcp-tools.md](skill/references/mcp-tools.md#workflow-tools)
- Commands and exit codes: [cli-commands.md](skill/references/cli-commands.md#workflows)
- Larger examples: [create-task.json](examples/workflow/create-task.json), and [a test you can run in your app](skill/references/upgrade-and-smoke.md#example-workflow)
- Design: [docs/workflow-design.md](docs/workflow-design.md)

## MCP servers

**The server inside the app** starts with the app and needs no installation: `http://127.0.0.1:9556/mcp`, as shown in the quick start.

**The standalone server**, `tauri-connector-mcp`, runs in the MCP client and connects to the app. Use it if the client starts before the app, if it does not reconnect after the app restarts, or if several apps run at once:

```json
{
  "mcpServers": {
    "tauri-connector": {
      "command": "tauri-connector-mcp",
      "args": ["--project", "my-app"]
    }
  }
}
```

It finds the app at the first tool call and connects again after the app restarts. `--project` is optional and selects one of several running apps.

Both offer the same tools with the same defaults; the standalone server adds `driver_session`, which chooses the app. For clients that load all tool descriptions at the start, `http://127.0.0.1:9556/mcp?tools=core` or `TAURI_CONNECTOR_MCP_TOOLS=core` in the standalone server's environment lists only the most used ones.

## Configuration

`tauri_plugin_connector::init()` uses the defaults. `ConnectorBuilder` changes them:

```rust
#[cfg(feature = "dev-connector")]
let builder = builder.plugin(
    tauri_plugin_connector::ConnectorBuilder::new()
        .project_name("my-app")
        .port_range(9600, 9700)
        .mcp_port_range(9700, 9800)
        .build(),
);
```

| Method | Default | Meaning |
|---|---|---|
| `port`, `mcp_port`, `bridge_port` | | An exact port. If it is busy, the connector does not start, and the app keeps running |
| `port_range`, `mcp_port_range` | 9555-9655, 9556-9656 | The first free port is used |
| `project_name` | `productName` | The name for `tauri-connector status` and `--project` |
| `bind_address` | `127.0.0.1` | `0.0.0.0` opens the connector to the network |
| `workflow_token` | `TAURI_CONNECTOR_WORKFLOW_TOKEN` | The token for workflows |
| `capture_preview_commands`, `capture_preview_paths` | none | Commands and fields whose content an IPC capture session may show |
| `disable_mcp` | | Only the WebSocket server |

The environment variables for ports, and which setting wins: [SETUP.md](skill/SETUP.md#ports).

The plugin's Cargo features `native-screenshot` (the WebView's own picture) and `xcap` (a picture of the window, not on Windows) are on by default. Without both, screenshots need [snapdom](https://github.com/zumerlab/snapdom) in the page.

## WebSocket API

The CLI, the standalone MCP server and the Bun scripts use the plugin's WebSocket on port 9555. You can use it directly:

```bash
bun -e "
const ws = new WebSocket('ws://127.0.0.1:9555');
ws.onopen = () => ws.send(JSON.stringify({
  id: '1', type: 'execute_js', script: 'document.title', window_id: 'main'
}));
ws.onmessage = (e) => { console.log(JSON.parse(e.data)); process.exit(0); };
setTimeout(() => process.exit(1), 15000);
"
```

A request has an `id`, a `type` and the fields of that type. The answer has the same `id` and either `result` or `error` (a text), and often `outcome` with `execution`, `effect` and `error.code`, as described in [troubleshooting.md](skill/references/troubleshooting.md#error-codes). The app ignores fields it does not know and refuses an unknown `type`.

`window_id` is `main` if you leave it out. The other fields mean the same as the parameters of the MCP tool:

| `type` | Fields |
|---|---|
| `ping` | |
| `execute_js` | `script`, `timeout_ms`, `read_only`, `window_id` |
| `dom_snapshot` | `mode`, `selector`, `max_depth`, `max_elements`, `max_tokens`, `no_split`, `time_budget_ms`, `include_refs`, `react_enrich`, `follow_portals`, `shadow_dom`, `window_id` |
| `search_snapshot` | `pattern`, `context`, `mode`, `fresh`, `window_id` |
| `get_cached_dom` | `max_chars`, `include_html`, `window_id` |
| `find_element` | `selector`, `strategy`, `target`, `limit`, `window_id` |
| `get_styles` | `selector`, `properties`, `window_id` |
| `get_pointed_element` | `window_id` |
| `interact` | `action`, `selector`, `strategy`, `x`, `y`, `value`, `direction`, `distance`, `target_selector`, `target_x`, `target_y`, `steps`, `duration_ms`, `drag_strategy`, `window_id` |
| `keyboard` | `action`, `selector`, `text`, `key`, `modifiers`, `window_id` |
| `locator` | `role`, `name`, `text`, `label`, `placeholder`, `alt`, `title`, `test_id`, `exact`, `first`, `last`, `nth`, `action`, `value`, `window_id` |
| `wait_for` | `selector`, `strategy`, `state`, `text`, `url`, `load_state`, `function`, `timeout`, `window_id` |
| `screenshot` | `selector`, `format`, `quality`, `max_width`, `max_bytes`, `annotate`, `save`, `output_dir`, `name_hint`, `window_id` |
| `window_list` | |
| `window_info`, `window_focus` | `window_id` |
| `window_resize` | `width`, `height`, `window_id` |
| `backend_state`, `bridge_status` | |
| `resources` | `action`, `request_id`, `all` |
| `ipc_execute_command` | `command`, `args`, `timeout_ms`, `window_id` |
| `ipc_monitor` | `action`, `window_id` |
| `ipc_get_captured` | `pattern`, `filter`, `since`, `since_mark`, `limit` |
| `ipc_emit_event` | `event_name`, `payload` |
| `ipc_listen` | `action`, `events`, `window_id` (without it: the whole app) |
| `event_get_captured` | `event`, `pattern`, `since`, `since_mark`, `limit` |
| `console_logs` | `lines`, `level`, `pattern`, `filter`, `since_mark`, `window_id` |
| `read_log_file` | `source`, `previous`, `lines`, `level`, `pattern`, `since`, `since_mark`, `window_id` (without it: all) |
| `runtime_get_captured` | `kind`, `level`, `pattern`, `since`, `since_mark`, `limit`, `window_id` (without it: all) |
| `clear_logs` | `source` |
| `artifact_list`, `artifact_read` | `kind`, `limit`; `artifact` |
| `artifact_compare`, `artifact_prune` | `before`, `after`, `threshold`; `keep`, `kind`, `delete_files` |
| `debug_mark` | `label` |
| `debug_snapshot` | `include_dom`, `include_screenshot`, `include_logs`, `include_ipc`, `include_events`, `include_runtime`, `since`, `since_mark`, `max_tokens`, `screenshot_name_hint`, `window_id` |
| `webview_act_and_verify` | `action`, `selector`, `text`, `key`, `target_selector`, `wait_for_selector`, `wait_for_text`, `timeout`, `verify_dom`, `verify_screenshot`, `include_logs`, `include_ipc`, `include_runtime`, `window_id` |

Two defaults differ from the MCP tools. `dom_snapshot` also returns the table of refs unless you send `include_refs: false`, and `debug_snapshot` and `webview_act_and_verify` include only what you ask for. The budget of a snapshot is 4000 tokens here too.

### Workflow requests

Workflows and the inspection tools have one `type` each. The tool's name goes into `operation`, its arguments in camelCase and the token into `args`:

```json
{ "id": "1", "type": "workflow", "operation": "workflow_get", "args": { "runId": "<id>", "authToken": "<token>" } }
{ "id": "2", "type": "inspection", "operation": "app_identity", "args": { "authToken": "<token>" } }
```

`workflow` has the five `workflow_*` tools, `inspection` has `app_identity`, `runtime_health`, `webview_select_element`, `ipc_capture`, `ipc_query`, `webview_screenshot` and the `artifact_*` tools. An error of these requests is a JSON object as text in `error`, with `code`, `stage` and `message`.

## How it works

**Running scripts.** The plugin puts a small script into each page. It opens a WebSocket to the plugin (port 9300-9400), and commands and results use this connection. They do not depend on `window.__TAURI__`, which is why the connector works where `tauri-plugin-mcp-bridge` fails with `__TAURI__ not available`. If the page is not connected yet, the plugin runs the script through Tauri's own `eval` and gets the answer as a Tauri event. A script that was sent is never sent again.

**Order of commands.** Commands that change a window take it for themselves, one after the other; reads share it. If the result of a command stays unknown, for example because the page never answered, its window is closed for further changes until the page answers after all, someone releases the window, or 60 seconds have passed. [More](skill/references/mcp-tools.md#calls-that-run-at-the-same-time).

**Screenshots.** The plugin first asks the WebView for a picture of the page. If that is not possible, it takes a picture of the window with [xcap](https://github.com/nashaofu/xcap) (not on Windows), and then tries snapdom in the page. Password fields and elements marked as sensitive are blacked out. If the page does not answer, you can get a picture in which they are not ([details](skill/references/mcp-tools.md#webview_screenshot)). A picture that is too large is scaled down.

**Refs.** An element keeps its ref, such as `@e5`, as long as it does not change. A new or changed element gets a new number, and a window never uses a number twice while the app runs, also not after a reload or after it was closed and opened again. An old ref therefore still works, or the command fails; it never means another element. After a restart of the app the numbers start again, so take a new snapshot.

**Finding the app.** At start the plugin writes `.connector.json` with its ports into the nearest `target/` directory above the executable. An app outside a `target/` directory uses `<app data>/<identifier>/.tauri-connector/`. If another running app already has the file, the name is `.connector-<pid>.json`. The clients read these files, starting from their working directory, and also ask the default ports ([which app they choose](skill/references/cli-commands.md#which-app-a-command-uses)). The file is removed when the app exits.

**Logs.** Console output and runtime errors are always recorded, IPC calls and events after you ask for it. Each source is a file with one JSON object per line in `<app data>/<identifier>/.tauri-connector/`. Each run starts with empty files; those of the run before are kept as `<name>.prev.log`. A second instance of the app has a directory of its own, `instances/<pid>/`. The last run of the app from another worktree moves to `instances/` too, instead of being deleted. The five newest finished runs stay there, and `executable.txt` says which executable wrote the logs beside it. Only the saved screenshots of all instances are together, in `artifacts/`. If the app data directory cannot be used, all of this goes to `.tauri-connector/` in the system's temporary directory. `tauri-connector identity` shows the directory in use as `logDir`.

## Project structure

```
plugin/                      tauri-plugin-connector: the plugin with its MCP server
  src/lib.rs                 plugin entry, ConnectorBuilder, commands for the page
  src/bridge.rs              connection to the pages; src/bridge/page.js runs in them
  src/server.rs              WebSocket server for the CLI and the standalone MCP server
  src/mcp.rs, mcp_tools.rs   MCP server; mcp_tool_schema.rs has the tool descriptions
  src/handlers/              the commands: snapshot, interact, eval, window, ipc, logs, debug
  src/screenshot/            capture, masks, scaling and encoding
  src/workflow/              workflows, their journal, and who may use a window
  js/                        scripts for clicks, input, scrolling, waiting and searching
crates/
  client/                    connector-client: connection, discovery, shared types
  cli/                       connector-cli: the tauri-connector binary
  mcp-server/                connector-mcp-server: the tauri-connector-mcp binary
skill/                       the skill; crates/cli/skill/ is a copy inside the CLI
examples/workflow-fixture/   native test app
cli/, server/                TypeScript CLI and MCP server with a part of the tools, not released
```

## Development verification

Use the committed lockfiles. Tests in a browser and tests in the real WebView are separate.

```sh
npm ci
npx playwright install chromium webkit
npm test
cargo fmt --all -- --check
cargo test --workspace --all-features --locked
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
npm run acceptance:check
bun install --frozen-lockfile --cwd cli && bun install --frozen-lockfile --cwd server
npm run check:typescript
npm run fixture:prepare
cargo build -p connector-cli -p connector-mcp-server --locked
cargo clean -p tauri-plugin-connector --manifest-path examples/workflow-fixture/Cargo.toml --target-dir target
cargo build --manifest-path examples/workflow-fixture/Cargo.toml --locked --target-dir target
node examples/workflow-fixture/scripts/tools-native-smoke.mjs
CONNECTOR_NATIVE_BENCHMARK=1 node examples/workflow-fixture/scripts/upgrade-native-test.mjs
CONNECTOR_NATIVE_PICKER_CYCLES=100 node examples/workflow-fixture/scripts/runtime-native-smoke.mjs
node examples/workflow-fixture/scripts/native-test.mjs     # macOS and Linux
```

Run the last four one after the other, with the screen unlocked. They need the ports 19555, 19556 and 19610 to 19632, keep their data apart from other apps, and stop only the app they started. The [fixture guide](examples/workflow-fixture/README.md) has more suites and options. CI also builds and tests the plugin with each combination of its screenshot features on macOS, Windows and Linux.

On a Mac you can check the types of the Linux code against real headers: `python3 scripts/prepare-linux-check.py /tmp/connector-linux`, then `bash scripts/check-linux-sysroot.sh /tmp/connector-linux/root`. This does not run anything on Linux. What was tested where is in the [acceptance report](docs/upgrade-implementation-status.md).

## License

MIT
