# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

Tauri v2 connector: a plugin + CLI + MCP server that lets agents inspect and drive running Tauri desktop apps (DOM snapshots, JS exec, clicks, screenshots, logs, IPC).

## Workspace layout (4 crates, versions locked together)

| Path | Package | What it is |
|------|---------|------------|
| `plugin/` | `tauri-plugin-connector` | Tauri v2 plugin; embedded WS bridge + MCP HTTP server. Edition 2024. |
| `crates/client/` | `connector-client` | Shared WebSocket client. No Tauri deps. Edition 2021. |
| `crates/cli/` | `connector-cli` | CLI binary `tauri-connector`. Edition 2021. |
| `crates/mcp-server/` | `connector-mcp-server` | Standalone stdio MCP binary `tauri-connector-mcp`. Edition 2021. |

All 4 crates share one version — never bump one alone. Releases go through the `/tauri-connector-release` skill (`.claude/skills/tauri-connector-release/SKILL.md`, local only; publish order: client → plugin → mcp-server → cli). Where its steps differ from this section, follow this section. Run `cargo publish` and push the `vX.Y.Z` tag only after CI has passed on that exact `main` commit: a published version can't be replaced, and `release.yml` fails the release without that CI run.

A version bump also changes the version requirements between the crates (`connector-client` in the other three, `connector-mcp-server` in `crates/cli`) and every install and upgrade snippet in `README.md` and `skill/`, including any left on an older version. It also adds `docs/release-notes/X.Y.Z.md`: `release.yml` creates the GitHub release with generated notes, so afterwards run `gh release edit vX.Y.Z --notes-file docs/release-notes/X.Y.Z.md`.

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
npm test # about 2 minutes; the JS suites also read plugin Rust sources
```

then run the native harness against the fixture app: the commands from `npm run fixture:prepare` onward in README.md § Development verification, then `node examples/workflow-fixture/scripts/native-test.mjs`, which is not in that list but which CI runs on macOS and Linux (sequentially, on an unlocked desktop, with ports 19555/19556 free).

Also run `npm test` when `skill/scripts/`, `scripts/`, `examples/workflow-fixture/`, `package.json`, `package-lock.json` or `.github/workflows/ci.yml` changed. It needs `npm ci && npx playwright install chromium` first, and again after every `package-lock.json` change: with a stale install or a missing Chromium build it hangs (in `plugin/tests/picker.test.cjs`) instead of failing.

If a file was moved, renamed or deleted, or `docs/upgrade-acceptance.json` changed, also `npm run acceptance:check`: the acceptance report links source and test files as evidence and CI fails on a missing path. `docs/upgrade-implementation-status.md` is generated from that JSON — regenerate it with `npm run acceptance:render`.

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
- **Editing `ci.yml`**: a new job goes in `aggregate`'s `needs` and in the job lists in `scripts/ci-aggregate.mjs` and `scripts/upgrade-contracts.test.mjs`. In `native-smoke`, keep rust-cache and the cargo build before the `download-artifact` steps — rust-cache prunes `target/debug` on an inexact restore, deleting a fixture binary staged earlier.
- **Vendored copies.** Each crate is published on its own and must package self-contained, so these files exist twice, guarded by byte-compare tests. Edit the canonical side, then copy it over the other:

  | Canonical | Copy |
  |-----------|------|
  | `plugin/src/mcp_tool_schema.rs` | `crates/mcp-server/src/mcp_tool_schema.rs` |
  | `skill/SKILL.md`, `skill/SETUP.md`, `skill/references/*.md` | `crates/cli/skill/` |
  | `plugin/js/scroll.js` | `crates/cli/src/scroll.js` |
  | `examples/inspection/picker-*.json` | `crates/client/tests/fixtures/inspection/` |

  `mcp_tool_schema.rs` stays serde_json-only — its copy compiles inside `connector-mcp-server`, which has no Tauri dependency — and keeps a single `use` line (its header comment explains why).
- **`skill/` is shipped product**, not local config: it's the agent skill users install via `npx skills add dickwu/tauri-connector`. Behavior changes to CLI/MCP tools need matching updates in `skill/SKILL.md` and `skill/references/` (then the copy above). `skill/SKILL.md` frontmatter `version:` must match the workspace crate version. A new reference doc also needs an entry in `SKILL_DOCS` (`crates/cli/src/skills.rs`). A new tool or command also needs a row in README.md's tool table, which no test checks.
- **Top-level `cli/` and `server/` are the TypeScript CLI and MCP server** — outside the Cargo workspace, CI and releases, and covering a subset of the Rust tools. Keep them in sync: when you change a tool or command that also exists there, make the matching change and type-check it with `./node_modules/.bin/tsc --noEmit` in that directory (after `bun install`).
- **`.claude/` is gitignored** — skills and settings there are local-only, not part of the repo.
- **`AGENTS.md` is generated from `CLAUDE.md`** for Codex. Edit `CLAUDE.md`, then run `sed '1s/CLAUDE/AGENTS/; 3s/Claude Code (claude.ai\/code)/Codex/' CLAUDE.md > AGENTS.md`.
- **Ports and discovery.** Defaults: WS 9555-9655, MCP HTTP 9556-9656 (`/mcp`, legacy `/sse`), internal bridge 9300-9400. Before touching port or discovery code, read the port rules (variables, precedence, port reuse) at the top of `crates/client/src/ports.rs` and app discovery in `crates/client/src/discovery.rs`. A running app advertises itself in `.connector.json` (nearest `target/` above its executable, else `<app-data>/.tauri-connector/`); the CLI and standalone MCP discover it from there.

## Git

Commit straight to `main`. Subjects are imperative sentence case without type prefixes (e.g. "Keep MCP schema parity tests off Tauri GUI deps", "Release 0.17.12").
