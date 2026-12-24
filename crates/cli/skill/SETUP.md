# Tauri Connector Setup

Adds `tauri-plugin-connector` to a Tauri v2 project (one with `src-tauri/tauri.conf.json`) and connects an agent to it.

- If the app already has the plugin, read [references/upgrade-and-smoke.md](references/upgrade-and-smoke.md) instead and keep the app's own feature names.
- `tauri-connector doctor`, run in the project root, shows at any point what is still missing.

These steps keep the connector out of release builds: the dependency is optional and is only compiled with the `dev-connector` Cargo feature. The older pattern without a feature still works, see [Without a Cargo feature](#without-a-cargo-feature).

## Step 0: Install the CLI

```bash
# macOS and Linux
brew install dickwu/tap/tauri-connector

# Any platform, with Rust
cargo install connector-cli connector-mcp-server --locked
```

This installs `tauri-connector` (the CLI) and `tauri-connector-mcp` (the standalone MCP server). Upgrade with `brew update && brew upgrade tauri-connector`, with the same `cargo install` command, or with `tauri-connector update`, which replaces the CLI binary only.

## Step 1: Add the dependency

In `src-tauri/Cargo.toml`, add these lines to the tables you already have:

```toml
[dependencies]
tauri-plugin-connector = { version = "0.18.0", optional = true }

[features]
dev-connector = ["dep:tauri-plugin-connector"]
```

The plugin needs Tauri 2.13 or newer, which needs Rust 1.92 or newer. If the app is also built for Android or iOS, put the dependency under `[target.'cfg(not(any(target_os = "android", target_os = "ios")))'.dependencies]`.

The app's own `Cargo.toml` needs the dependency even if another crate of the workspace registers the plugin, because Tauri knows only the permissions of an app's direct dependencies. Without it the app stops at its start with `UnknownManifest { key: "connector", ... }`, or, if the capability is in `capabilities/`, the build fails with `Permission connector:default not found`.

## Step 2: Register the plugin

```rust
// src-tauri/src/lib.rs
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

If the app already calls `.setup(...)`, add the `#[cfg]` block to that closure. A builder keeps only one.

## Step 3: Allow the connector's commands

Create `src-tauri/capabilities-dev/dev-connector.json`:

```json
{
  "$schema": "../gen/schemas/desktop-schema.json",
  "identifier": "dev-connector",
  "description": "Development only: lets the page report to tauri-plugin-connector",
  "windows": ["*"],
  "permissions": ["connector:default"]
}
```

Keep this file out of `src-tauri/capabilities/`. Tauri loads everything in that directory into every build, and a release build without the plugin fails on the unknown permission. Step 2 adds the file at run time instead.

The page uses this permission to send console logs, IPC calls and picked elements to the plugin. Without it, scripts and screenshots still work but those stay empty, so `doctor` reports a missing permission as a failure. If you list the connector's permissions one by one, list all that `connector:default` contains.

The connector does not need `withGlobalTauri`, and it works under a strict Content-Security-Policy. The page also needs `core:event:allow-emit`, which is part of `core:default`: until its connection to the plugin is up, or if the policy blocks that connection, it sends its answers as Tauri events.

## Step 4: Add a dev script

In `package.json`:

```json
{
  "scripts": {
    "tauri:dev": "tauri dev --features dev-connector"
  }
}
```

From now on start the app with `bun run tauri:dev`, `npm run tauri:dev` or `cargo tauri dev --features dev-connector`. Plain `tauri dev` and `tauri build` leave the connector out.

## Step 5: Install snapdom (optional)

Screenshots use the WebView's own snapshot or the native window capture. Both need nothing from the page. Only `source: "dom_rendering"` and the fallback renderer for systems without native capture need `@zumer/snapdom`. Install it (`npm install @zumer/snapdom`, `bun add ...` or `pnpm add ...`) and expose it in the app's entry point:

```typescript
import { snapdom } from '@zumer/snapdom';
window.snapdom = snapdom;
```

A bundler does not expose it for you. Without `window.snapdom`, such a request fails and names this step. Use version 3.11.1 or newer: older ones draw more pages, or parts of them, in the wrong place, often without a warning.

## Step 6: Connect an MCP client

The plugin's own MCP server starts together with the app. Add it to `.mcp.json` in the project root:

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

`"type": "http"` is required. Claude Code reads an entry with a `url` but no `type` as a broken stdio server and skips it.

Use the standalone server instead when the client starts before the app, when the client does not reconnect after the app restarts (for example on every Rust rebuild), or when several apps run at once:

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

It finds the running app at the first tool call, reconnects after the app restarts, and forwards every call to the app. `--project` is optional. It selects one app by project name, Cargo package, app name, app id or directory. In an `env` block, `TAURI_CONNECTOR_HOST` and `TAURI_CONNECTOR_PORT` set a fixed address and `TAURI_CONNECTOR_WORKFLOW_TOKEN` carries the workflow token.

**Fewer tools.** Some clients load every tool description at the start of a session. They can ask for the most used tools only: `http://127.0.0.1:9556/mcp?tools=core`, or `"env": { "TAURI_CONNECTOR_MCP_TOOLS": "core" }` for the standalone server. The list then has the tools for reading and changing the page, screenshots, windows, console logs, `debug_snapshot`, `debug_mark`, `ipc_execute_command`, `resources` and `list_devices`, in the standalone server also `driver_session`. The other tools still work when they are called by name.

## Step 6b: Turn on workflows (optional)

`workflow_run` and `tauri-connector workflow` execute a known sequence of steps inside the app. They need a token that the app and the client share. It must have at least 32 bytes; a shorter one is ignored with a warning on stderr.

```bash
export TAURI_CONNECTOR_WORKFLOW_TOKEN="$(openssl rand -hex 32)"
bun run tauri:dev                        # the plugin reads the variable at startup
tauri-connector workflow capabilities    # expect "authentication": { "configured": true }
```

- The CLI and `tauri-connector-mcp` read the same variable. With the embedded MCP server, pass `authToken` as a tool argument next to `spec`.
- Or set it in code, from the app's own configuration: `ConnectorBuilder::new().workflow_token(token)`.
- Without a token only `workflow_run`, `_get`, `_cancel` and `_resume` are locked. Once a token is set, `app_identity`, `runtime_health`, the element picker, IPC capture and screenshots with inspection options need it too, and `status` shows the app as `unauthorized` to a client that does not send it.
- Keep the token out of specs, inputs, checked-in files, logs and prompts.

Run history is stored in private files in the app's data directory. This is not available on Windows, where workflows fail with `persistence_unavailable`.

## Step 7: Run and check

```bash
bun run tauri:dev
```

Look for these lines:

```
[connector][bridge] Internal bridge on port 9300
[connector][mcp] MCP ready for 'App Name' — url: http://127.0.0.1:9556/mcp (/sse legacy)
[connector] Plugin ready for 'App Name' (com.app.id) — WS on 127.0.0.1:9555
```

Then check the whole setup from another terminal, in the project root:

```bash
tauri-connector status     # the app, its project, PID and ports
tauri-connector doctor     # every step above, with a Fix: line for each problem
```

`doctor --no-runtime` skips the checks that need the running app, `doctor --json` is for scripts. The CLI, the standalone MCP server and the Bun scripts find the app through a `.connector.json` file that the plugin writes into the `target/` directory of the build, or into the app's data directory for an installed app.

## Step 8: Announce the app to Claude Code (optional)

```bash
tauri-connector hook install     # tauri-connector hook remove undoes it
```

This adds a `UserPromptSubmit` hook to `.claude/settings.local.json`, unless the repository's `.claude/settings.json` already runs it. While the app runs, each prompt mentions its ports and the connector tools. When the app is not running it prints nothing.

## Ports

| Server | Default range | Exact port | Range |
|---|---|---|---|
| WebSocket (CLI, standalone MCP, scripts) | 9555-9655 | `TAURI_CONNECTOR_PORT`, `.port(..)` | `TAURI_CONNECTOR_PORT_RANGE`, `.port_range(..)` |
| MCP over HTTP (`/mcp`; `/sse` for old clients) | 9556-9656 | `TAURI_CONNECTOR_MCP_PORT`, `.mcp_port(..)` | `TAURI_CONNECTOR_MCP_PORT_RANGE`, `.mcp_port_range(..)` |
| Internal bridge between page and plugin | 9300-9400 | `TAURI_CONNECTOR_BRIDGE_PORT`, `.bridge_port(..)` | `TAURI_CONNECTOR_BRIDGE_PORT_RANGE` |

The variables belong in the app's environment, the methods to `ConnectorBuilder`. For each server the first of these wins: exact port in code, exact port in the environment, range in the environment, range in code, default.

- **Exact ports never move.** If the port is busy, the connector does not start. The app keeps running, the log says why, and `status` shows the app as `failed` with the reason. An invalid value also keeps the connector off.
- **Ranges** (`START-END`) take the first free port. An invalid range is logged and ignored.
- **Remembered ports.** Within a range an app first tries the WebSocket and MCP ports it had last time, so several apps on the default ranges keep their ports whichever starts first. They are stored in `<app data>/<identifier>/.tauri-connector/ports.json`. `TAURI_CONNECTOR_REMEMBER_PORTS=0` turns this off. For a port that must never change, use an exact port.
- `.connector.json` always records the ports in use. On the client side `TAURI_CONNECTOR_PORT` is the default of `--port`, and `TAURI_CONNECTOR_PORT_RANGE` is the range that discovery scans, so the app and its clients can share one environment.

## Other options

Use `ConnectorBuilder` instead of `init()`:

```rust
#[cfg(feature = "dev-connector")]
let builder = builder.plugin(
    tauri_plugin_connector::ConnectorBuilder::new()
        .project_name("my-app")      // shown by `status`, matched by `--project` (default: productName)
        .port_range(9600, 9700)      // WebSocket ports
        .mcp_port_range(9700, 9800)  // MCP ports
        .build(),
);
```

`.disable_mcp()` turns the embedded MCP server off. `.bind_address("0.0.0.0")` opens the connector to the network; the default is `127.0.0.1`.

**Faster screenshots in dev builds.** Decoding and encoding images is slow without optimisation. This compiles all dependencies, not your own code, with optimisation. The next full build takes longer:

```toml
# Cargo.toml of the workspace root
[profile.dev.package."*"]
opt-level = 2
```

## Without a Cargo feature

The older pattern compiles the plugin into debug builds of the app. It needs no dev script, but `tauri build` still compiles the plugin and its dependencies. Differences from the steps above:

- Step 1: a plain dependency, `tauri-plugin-connector = "0.18.0"`, and no feature.
- Step 2: `#[cfg(debug_assertions)]` instead of `#[cfg(feature = "dev-connector")]`, and no `add_capability` call.
- Step 3: `"connector:default"` in the `permissions` of `src-tauri/capabilities/default.json`.
- Step 4: not needed. Start the app with `tauri dev`.

`doctor` accepts both patterns and suggests moving to the feature. `doctor --json` reports the pattern as `setup_pattern`: `feature-gated`, `legacy`, `none` (the plugin is not registered) or `mixed` (everything else, for example when `doctor` cannot tell whether release builds register the plugin).
