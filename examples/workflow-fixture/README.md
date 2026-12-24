# Isolated native workflow fixture

This standalone Tauri/Wry application exercises the actual plugin in a native WebView. Its React form submits through a Tauri command into a small Rust store. The store has no business-service connection, and the harness independently checks its save count and submitted values from an atomic JSON evidence file.

The app uses only local WebSocket port **19555** and MCP port **19556**, plus the plugin's internal bridge. The harness refuses occupied external ports, creates its own random host credential and application identifier, and terminates only the fixture process it starts. Generated React assets and evidence are ignored. The fixture Cargo.lock and root npm lockfile are tracked; React and Playwright are test-only dependencies. The application loads generated React assets locally without a CDN.

From the repository root, install the locked test dependencies, prepare the assets, then build and run:

```bash
npm ci
npm run fixture:prepare
cargo clean -p tauri-plugin-connector --manifest-path examples/workflow-fixture/Cargo.toml --target-dir target
cargo build --locked --manifest-path examples/workflow-fixture/Cargo.toml --target-dir target
node examples/workflow-fixture/scripts/native-test.mjs
```

On Linux, first install the packages in `LINUX_LIBRARIES` in `.github/workflows/ci.yml`: the fixture builds the connector with `xcap` as well as `native-screenshot`. Without a display, add `xvfb`, `dbus-x11` and `xdotool`, and run each script under `dbus-run-session -- xvfb-run -a`.

The targeted `cargo clean` removes only generated plugin artifacts before switching between the root workspace and this standalone fixture; sharing `target/` across their feature graphs can otherwise reuse incompatible Tauri metadata. Run builds sequentially.

Fixture options (environment variables read at launch):

- `CONNECTOR_FIXTURE_PORT=<port>`: connector port instead of the default 19555, e.g. one in the 9555-9655 discovery range for `status` port-scan checks (MCP uses port + 1).
- `CONNECTOR_FIXTURE_BACKGROUND=1`: do not take the keyboard focus. The windows stay above others, because macOS suspends the page of a covered window.
- `CONNECTOR_FIXTURE_CSP=strict`: serve the page under a strict Content-Security-Policy (no inline scripts or eval) to check that the connector works under CSP.
- `CONNECTOR_FIXTURE_OVERLAY=1`: use the macOS Overlay title bar style so the webview spans the title bar, to check capture geometry.

The full native suite includes the genuine 30-second lost-response timeout. `--skip-unknown` skips that long test for development. `CONNECTOR_FIXTURE_BINARY` can select a different fixture binary; `CONNECTOR_FIXTURE_OUTPUT` can select an evidence directory. Do not point either harness at a production application's binary.

The suite checks:

- The four-step create-task example, strict dialog scope, result binding and goal verification, with quotes, backslashes, newlines, Unicode and template-expression text in an actual React controlled textarea.
- The exact value observed by the Rust save command and one native save per intended action.
- Four separate caller submissions compared with one combined workflow, over the same UI/service path and assertions. Timings are recorded, with no claim of a fixed speedup.
- Two-client run-key deduplication, conflicting inputs, disconnect/resubmit, cancellation and subsequent resource availability.
- A native write that takes over two seconds, an exception after a native write, and a never-returning write response. The latter must report `outcome_unknown`, retain one write, clean pending waiters and block a conflicting write.

The exception test also checks that a known failure keeps nothing locked, although its write happened. The lost-response test then leaves the window quarantined, so it runs in a fresh fixture process with its own journal.

Evidence includes `native-results.json`, the combined report, the independent native store and the app log. Credentials are not written to those files. A unique application identifier gives each harness invocation a separate local journal; that test journal remains in the platform application-data directory for inspection.

The checked-in records in `validation/macos-native-results.json` and `validation/macos-feature-off-results.json` capture the actual macOS runs. These records are historical; current upgrade evidence and per-platform status are in `docs/upgrade-implementation-status.md`. CI configures native WebViews separately for macOS, Windows and Linux (Xvfb/WebKitGTK), and never labels browser or mock results as native.

`scripts/tools-native-smoke.mjs` covers the everyday tools: snapshots, refs remembered over a change of the page and a reload, clicks and the other actions, keyboard input, waits, locators, searches, IPC and event capture (also after the page has reloaded), the health check, logs and the plain screenshot. The same steps run over the WebSocket and both MCP servers. The CLI commands for them follow, with `doctor`. Effects are read from the page's own event record. Pictures of pages made for the purpose show that password fields and sensitive elements stay hidden, also while they move, that labels sit only on elements a ref still means, and that a byte limit is kept. A page with an image that never arrives must be usable at once, also after a reload, and a command sent while a page is replaced must run on the new one. On macOS the window is also captured as the desktop shows it; elsewhere the results list these two steps as skipped, with the reason. The standalone MCP server and the CLI are given no port, so the script also checks that they find the app, again after a restart on other ports and when it runs outside its project. It needs the CLI and MCP server binaries, uses ports 19610 to 19632 and leaves the mouse, the keyboard and their focus alone. Its window closes by itself; leave it open and the screen unlocked until then:

```bash
cargo build --locked -p connector-cli -p connector-mcp-server
node examples/workflow-fixture/scripts/tools-native-smoke.mjs
```

`scripts/screenshot-native-test.mjs` measures protected screenshots pixel by pixel: colour markers at the corners, the password mask, pictures of single elements, and reading, saving and comparing them later. It uses the same ports as the full suite and takes the focus:

```bash
node examples/workflow-fixture/scripts/screenshot-native-test.mjs
```

To verify the optional connector feature is absent from a running app:

```bash
cargo check --locked --manifest-path examples/workflow-fixture/Cargo.toml --no-default-features --target-dir target
cargo build --locked --manifest-path examples/workflow-fixture/Cargo.toml --no-default-features --target-dir target
node examples/workflow-fixture/scripts/feature-off-test.mjs
```

Rebuild with default features before running the main native suite again. The feature-off capability directory contains no connector permission; connector permissions are registered only inside the enabled feature.

These tests prove synthetic DOM interactions in an actual native WebView and the isolated Rust fixture's state. They do not prove operating-system-native input, production persistence, business-provider correlation, arbitrary exactly-once execution or untested operating systems. The DOM unit/browser fixture remains in `plugin/tests/workflow/`; it is a separate layer, not a substitute for this native run.
