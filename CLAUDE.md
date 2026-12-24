# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

Tauri v2 connector: a plugin + CLI + MCP server that lets agents inspect and drive running Tauri desktop apps (DOM snapshots, JS exec, clicks, screenshots, logs, IPC).

## Workspace layout (4 crates, versions locked together)

| Path | Package | What it is |
|------|---------|------------|
| `plugin/` | `tauri-plugin-connector` | Tauri v2 plugin; embedded WS bridge + MCP HTTP server. Edition 2024. |
| `crates/client/` | `connector-client` | Code the other three share: WebSocket client, app discovery, MCP protocol and tool arguments. No Tauri deps. Edition 2021. |
| `crates/cli/` | `connector-cli` | CLI binary `tauri-connector`. Edition 2021. |
| `crates/mcp-server/` | `connector-mcp-server` | Standalone stdio MCP binary `tauri-connector-mcp`. Edition 2021. |

All 4 crates share one version — never bump one alone. Releases go through the `/tauri-connector-release` skill (`.claude/skills/tauri-connector-release/SKILL.md`, local only; publish order: client → plugin → mcp-server → cli). Where its steps differ from this section, follow this section. Run `cargo publish` and push the `vX.Y.Z` tag only after CI has passed on that exact `main` commit: a published version can't be replaced, and `release.yml` fails the release without that CI run or if the tag doesn't match the version of all four crates.

A version bump also changes the version requirements between the crates (`connector-client` in the other three, `connector-mcp-server` in `crates/cli`) and every install and upgrade snippet in `README.md` and `skill/`, including any left on an older version. It also turns `docs/release-notes/unreleased.md` into `docs/release-notes/X.Y.Z.md`: `release.yml` creates the GitHub release with generated notes, so afterwards run `gh release edit vX.Y.Z --notes-file docs/release-notes/X.Y.Z.md`.

A released crate accepts every later patch version of `connector-client` and `connector-mcp-server` (`"0.17.12"` in a `Cargo.toml` means `^0.17.12`). A patch release must therefore keep each public function that a released 0.17 crate calls, or that crate no longer compiles after a `cargo update`. Removing or changing one needs a new minor version.

Three `Cargo.lock` files are tracked, and CI runs cargo with `--locked`. After changing a crate version or any Rust dependency, refresh and commit all three:

```bash
cargo update --workspace
cargo update --manifest-path examples/workflow-fixture/Cargo.toml -p tauri-plugin-connector -p connector-client # the native test app, a separate workspace
cp Cargo.lock plugin/Cargo.lock # a snapshot: cargo never reads it and no test checks it
```

## Done gate

Run after any code change; all must pass before work is complete:

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p connector-cli -p connector-mcp-server -p connector-client
```

If `plugin/` changed, also:

```bash
cargo test -p tauri-plugin-connector
cargo check -p tauri-plugin-connector --no-default-features # docs.rs builds this way
npm test # a few minutes; the JS suites also read plugin Rust sources
```

then run the native harness against the fixture app: the commands from `npm run fixture:prepare` onward in README.md § Development verification, one after the other, on an unlocked desktop, with the ports named there free.

Also run `npm test` when `skill/scripts/`, `cli/`, `server/`, `scripts/`, `examples/workflow-fixture/`, `package.json`, `package-lock.json` or `.github/workflows/` changed. It needs `npm ci && npx playwright install chromium webkit` first, and again after every `package-lock.json` change; without them it stops at once and says so. When `skill/scripts/`, `cli/` or `server/` changed, also run `npm run check:typescript`, after `bun install` in `cli/` and in `server/`.

If a file was moved, renamed or deleted, or `docs/upgrade-acceptance.json` or `docs/acceptance/` changed, also `npm run acceptance:check`: the acceptance report links source and test files as evidence and CI fails on a missing path. `docs/upgrade-implementation-status.md` is generated from those JSON files — regenerate it with `npm run acceptance:render`.

## Where code lives

| What | Where |
|------|-------|
| WebSocket commands | fields in `plugin/src/protocol.rs`, dispatch in `server.rs`, work in `handlers/` and, for pictures, `screenshot/` |
| Code that runs in the page | `plugin/js/`, and beside its Rust code: `bridge/page.js`, `capture/page.js`, `picker/page.js`, `workflow/page.js`, `screenshot/geometry.js`, `semantic/core.js`, `runtime/` |
| Outcomes and error codes | `crates/client/src/outcome.rs` and `error.rs`; which commands wait for each other: `plugin/src/workflow/resources.rs` |
| What both MCP servers share | `crates/client/src/mcp_protocol.rs` (the protocol) and `tool_command.rs` (arguments, defaults, results) |
| CLI | flags in `crates/cli/src/args.rs`, dispatch in `run/`, work in `commands/` |

## Gotchas

- **CI builds, tests and lints `plugin/` (`-D warnings`) under four feature sets** — `''`, `xcap`, `native-screenshot`, `xcap,native-screenshot` — on Linux, macOS and Windows. After touching `#[cfg(feature = …)]` or OS-gated code, run `cargo clippy -p tauri-plugin-connector --all-targets --no-default-features --features "<set>" -- -D warnings` for each set. On a Mac, also run the Linux type-check: code that only macOS uses is dead code elsewhere, which failed CI for 0.17.4 and 0.17.5 although all four sets pass on a Mac.

  ```bash
  # once, after `npm ci` and `rustup target add x86_64-unknown-linux-gnu`; downloads pinned Debian headers
  npm run fixture:prepare && python3 scripts/prepare-linux-check.py /tmp/connector-linux
  # if rustup defaults to x86_64 on Apple silicon, prefix both this and `rustup target add` with RUSTUP_TOOLCHAIN=stable-aarch64-apple-darwin
  RUSTFLAGS="-D warnings" bash scripts/check-linux-sysroot.sh /tmp/connector-linux/root
  ```
- **`gio`, `cairo-rs`, `webview2-com` and `windows` stay on the versions Tauri resolves**, because the plugin exchanges their types with `wry`. If you bump one alone, cargo silently keeps two versions and only the Linux or Windows build breaks. Each must appear once in `Cargo.lock`.
- **The workflow journal is Unix-only by design.** Elsewhere it fails closed (`persistence_unavailable`) and the non-Unix tests assert exactly that; tests of successful durable workflows go in the `cfg(unix)` module (`plugin/src/workflow/service_tests.rs`).
- **A script sent with `PageScript::trusted` must be a single expression**, because the page compiles `return (<script>)`. A test in `plugin/src/server.rs` compiles the scripts of every command, so a new command needs an example request there.
- **A new MCP tool** goes in `mcp_tool_schema.rs` (and its copy), `crates/client/src/tool_command.rs` and `crates/mcp-server/tests/tool-commands.json`; tests fail if one is missing.
- **Editing `ci.yml`**: a new job goes in `aggregate`'s `needs` and in the job lists in `scripts/ci-aggregate.mjs` and `scripts/upgrade-contracts.test.mjs`. Linux packages go in `LINUX_LIBRARIES`, which every job that needs them installs. In `native-smoke`, keep rust-cache and the cargo build before the `download-artifact` steps — rust-cache prunes `target/debug` on an inexact restore, deleting a fixture binary staged earlier.
- **Vendored copies.** Each crate is published on its own and must package self-contained, and the skill's scripts must run without the rest of the repo. So these files exist more than once, guarded by byte-compare tests. Edit the canonical side, then copy it over the others:

  | Canonical | Copy |
  |-----------|------|
  | `plugin/src/mcp_tool_schema.rs` | `crates/mcp-server/src/mcp_tool_schema.rs` |
  | `skill/SKILL.md`, `skill/SETUP.md`, `skill/references/*.md` | `crates/cli/skill/` |
  | `examples/inspection/picker-*.json` | `crates/client/tests/fixtures/inspection/` |
  | `skill/scripts/connector.ts` | `cli/src/connector.ts`, `server/src/connector.ts` |

  `mcp_tool_schema.rs` uses only `serde_json` and `connector_client` — its copy compiles inside `connector-mcp-server`, which has no Tauri dependency — and keeps a single `use` line (its header comment explains why).
- **The setup steps exist three times**: in `skill/SETUP.md`, in `crates/client/src/setup.rs` (the answer of `get_setup_instructions`) and as the `Fix:` texts of `doctor` (`crates/cli/src/doctor/setup.rs`). Tests compare the code blocks of the last two with SETUP.md, so change all three together.
- **`skill/` is shipped product**, not local config: it's the agent skill users install via `npx skills add dickwu/tauri-connector`. Behavior changes to CLI/MCP tools need matching updates in `skill/SKILL.md` and `skill/references/` (then the copy above). `skill/SKILL.md` frontmatter `version:` must match the workspace crate version. A new reference doc also needs an entry in `SKILL_DOCS` (`crates/cli/src/skills.rs`). A new tool or command also needs a row in README.md's tool table, which no test checks. Keep `SKILL.md` below 15 KB: agents load all of it, so details go in `references/`.
- **Top-level `cli/` and `server/` are the TypeScript CLI and MCP server** — outside the Cargo workspace and releases, and covering a subset of the Rust tools. CI type-checks and tests them. Keep them in sync: when you change a tool or command that also exists there, make the matching change.
- **`.claude/` is gitignored** — skills and settings there are local-only, not part of the repo.
- **`AGENTS.md` is generated from `CLAUDE.md`** for Codex. Edit `CLAUDE.md`, then run `sed '1s/CLAUDE/AGENTS/; 3s/Claude Code (claude.ai\/code)/Codex/' CLAUDE.md > AGENTS.md`.
- **Ports and discovery.** Defaults: WS 9555-9655, MCP HTTP 9556-9656 (`/mcp`, legacy `/sse`), internal bridge 9300-9400. Before touching port or discovery code, read the port rules (variables, precedence, port reuse) at the top of `crates/client/src/ports.rs` and app discovery in `crates/client/src/discovery.rs`. A running app advertises itself in `.connector.json` (nearest `target/` above its executable, else `<app-data>/.tauri-connector/`), a second instance in `.connector-<pid>.json` beside it; the CLI and standalone MCP discover it from there.

## Git

Commit straight to `main`. Subjects are imperative sentence case without type prefixes (e.g. "Keep MCP schema parity tests off Tauri GUI deps", "Release 0.17.12").
