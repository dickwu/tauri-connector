# Upgrade an existing app and test it

For an app that already has the connector: change its version, check that the running app really has it, and run one harmless flow. This does not include releasing the app or sending its real forms. If the user asked for a certain test, do that one.

## Upgrade

1. Read the app's own instructions, its `Cargo.toml`, features, Tauri configuration and start scripts. Note the uncommitted changes and keep a copy of the lockfile.
2. Compare the versions: `tauri-connector status` shows the plugin in the running app, `tauri-connector update --check` the newest release. A new CLI does not change a plugin that is already compiled into an app.
3. Raise the version of `tauri-plugin-connector` in the app's `Cargo.toml`. Keep the feature name and all other pins. Then update only the two connector crates, with one `--precise` for both:

   ```bash
   cargo update --manifest-path src-tauri/Cargo.toml -p tauri-plugin-connector -p connector-client --precise 0.18.0
   cargo tree --manifest-path src-tauri/Cargo.toml --locked --features dev-connector -i tauri-plugin-connector
   ```

   Do not run a bare `cargo update`, and do not add `--recursive`. A new version can still need other changes, so compare the lockfile with your copy and look into anything unexpected.

   **0.17.11 and newer need Tauri 2.13** (on Linux `webkit2gtk` 3). If the command reports a conflict on `tauri`, `tauri-utils` or `webkit2gtk-sys`, move the Tauri crates too, with any other `tauri-plugin-*` that the app uses. Raise a `tauri = "~2.12"` or `"=2.12"` requirement first:

   ```bash
   cargo update --manifest-path src-tauri/Cargo.toml -p tauri -p tauri-build -p tauri-plugin-connector -p connector-client
   ```

   This is an upgrade of Tauri, not only of the connector: say so to the user.

   For a git dependency leave `--precise` out; the command then takes the newest commit of the branch. For a path dependency update that checkout.
4. Update the rest as well, but never without the plugin: the new CLI and MCP server cannot do everything with an app whose plugin is older.
   - The CLI and the standalone MCP server: `brew update && brew upgrade tauri-connector`, or `cargo install connector-cli connector-mcp-server --locked`. `tauri-connector update` replaces only the CLI.
   - This skill: `npx skills add dickwu/tauri-connector` in the project, or with `-g` if it is installed in the home folder. It replaces the installed copy and its scripts. Without `-g`, a copy in the home folder stays as it is.

   Then run `tauri-connector doctor --no-runtime`. It lists old copies of the skill with the command that replaces them. After 0.17.12 or older it can ask for two more repairs: `"type": "http"` in an MCP entry that has a `url`, and `tauri-connector hook install` once more, because the hook entry of those versions never ran.
5. Rebuild and restart the app. Until then the old plugin runs.

## Keep the test away from other work

Look for running apps, dev servers and builds first. Two checkouts can share one `target/` directory through a symlink, so compare real paths.

If another build uses the same files:

- Set a new `CARGO_TARGET_DIR` for the test. Do not clean the shared one.
- Check that the frontend's output and cache are separate too. Read the dev script: some also pull from git or synchronise packages. In that case start the frontend yourself and empty Tauri's `build.beforeDevCommand`.
- Put a unique `identifier`, the `build.devUrl` of your test server, an empty `build.beforeDevCommand` and a visible window into a temporary file for `tauri dev --config`. A different identifier separates the data that the app stores through Tauri's data directory, but not a database or an account with a fixed address.

For a Next.js app, for example:

```bash
bun --bun next dev --turbopack --hostname 127.0.0.1 --port <free-port>
CARGO_TARGET_DIR=<new-directory> bun run tauri dev --no-watch --config <temporary-config.json> --features dev-connector -- --locked
```

Remember which processes you started, and stop only those at the end.

## Make sure you test the right process

`tauri-connector status` lists the running apps. Compare `pid` and the executable with the process you started: two instances of an app can have the same identifier. The app writes its ports into `.connector.json` in the `target/` directory of its build, also with a custom `CARGO_TARGET_DIR`. If another running app already uses that file, the name is `.connector-<pid>.json`. Do not delete the file of another process.

With several apps, name the port:

```bash
tauri-connector --port <ws-port> state                   # app, versions, windows
tauri-connector --port <ws-port> bridge                  # does the page answer?
tauri-connector --port <ws-port> workflow capabilities
```

The embedded MCP server has a port of its own, `mcp_port` in the same file.

## The token

Workflows need `TAURI_CONNECTOR_WORKFLOW_TOKEN` in the app and in the client ([SETUP.md](../SETUP.md), Step 6b). Generate a new one for the test and set it before you start the app. Do not print it, and do not write it into the spec, a command line, a file in the repository or a report. `workflow capabilities` must show `authentication.configured: true`.

## A harmless flow

Use an action that changes nothing important, or a separate test form. If there is none, add a small panel to the page with `webview_execute_js`: a labelled text field, a button and an output element. The button copies the text into the output's `data-value` and counts its clicks in the panel's `data-clicks`, starting at `"0"`. It must not call the app's own code. Remove the panel afterwards.

Such a panel tests the connector in the real WebView. It does not test the app's own forms or its backend; for that use the real form with a separate database.

The example below waits for the panel, fills the field, clicks the button once, reads the output and the counter, and checks both. The text has quotes, a backslash, a line break and Unicode on purpose.

### Example workflow

Create the panel first. The test ids must not exist elsewhere in the app. Use a new `runKey` for each new test, and the same one if you repeat a call whose answer was lost.

```json
{
  "schemaVersion": 1,
  "runKey": "isolated-smoke-unique-001",
  "deadlineMs": 30000,
  "inputs": {"message": "Connector \"smoke\" \\ path\n中文 ${literal}"},
  "steps": [
    {
      "id": "ready",
      "op": "wait",
      "condition": {"kind": "element", "target": {"by": "testId", "value": "connector-smoke-panel"}, "state": "visible"}
    },
    {
      "id": "fill",
      "op": "fill",
      "target": {"by": "testId", "value": "connector-smoke-input", "scope": {"by": "testId", "value": "connector-smoke-panel"}},
      "value": {"fromInput": {"key": "message"}},
      "expect": {"kind": "valueEquals", "target": {"by": "testId", "value": "connector-smoke-input", "scope": {"by": "testId", "value": "connector-smoke-panel"}}, "expected": {"fromInput": {"key": "message"}}}
    },
    {
      "id": "check",
      "op": "click",
      "target": {"by": "testId", "value": "connector-smoke-check", "scope": {"by": "testId", "value": "connector-smoke-panel"}},
      "expect": {"kind": "attributeEquals", "target": {"by": "testId", "value": "connector-smoke-output", "scope": {"by": "testId", "value": "connector-smoke-panel"}}, "name": "data-value", "expected": {"fromInput": {"key": "message"}}}
    },
    {
      "id": "read",
      "op": "query",
      "target": {"by": "testId", "value": "connector-smoke-output", "scope": {"by": "testId", "value": "connector-smoke-panel"}},
      "query": {"kind": "attribute", "name": "data-value"},
      "expect": {"kind": "result", "stepId": "read", "pointer": "/value", "operator": "eq", "expected": {"fromInput": {"key": "message"}}}
    },
    {
      "id": "count",
      "op": "query",
      "target": {"by": "testId", "value": "connector-smoke-panel"},
      "query": {"kind": "attribute", "name": "data-clicks"},
      "expect": {"kind": "result", "stepId": "count", "pointer": "/value", "operator": "eq", "expected": "1"}
    }
  ],
  "goal": {
    "kind": "all",
    "conditions": [
      {"kind": "result", "stepId": "read", "pointer": "/value", "operator": "eq", "expected": {"fromInput": {"key": "message"}}},
      {"kind": "result", "stepId": "count", "pointer": "/value", "operator": "eq", "expected": "1"}
    ]
  }
}
```

Then send the same spec again with the same key. You must get the same `runId`, and the counter must still be 1. Never test this with a real write.

The test passed if `status` is `completed`, `goalStatus` is `passed`, and all steps are completed. The report shows the text and the counter as `[redacted]`, because it hides the values of a spec. That the text came back unchanged and the counter is 1 is proved by `verification: passed` of the steps `read` and `count`. If the outcome is unknown, read `workflow get` and its `allowedNextActions`. Do not force the write through with a new key.

## Finish

- Remove the panel and stop the processes you started, also the dev server.
- Check that `Cargo.toml` and the lockfile contain only the intended changes.
- Report the connector version, what you built and checked, which app and window you tested, the result of the workflow, and what you did not test. A test on macOS says nothing about Windows or Linux. Workflows do not run on Windows (`persistence_unavailable`); use single commands there.

## Inspection tools

`tauri-connector bridge` shows `inspectionProtocolVersion`. If it is missing, the plugin is too old for the element picker, IPC capture sessions, `app_identity` and `runtime_health`. A session of the picker or of IPC capture belongs to one app process, one window and one page, and cannot be used after a restart.
