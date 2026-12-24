//! The guide both MCP servers return from `get_setup_instructions`.

/// How to add this version of the plugin to a Tauri v2 app.
pub fn instructions(version: &str) -> String {
    GUIDE.replace("{version}", version)
}

// The code blocks are those of skill/SETUP.md, which has the details; a test
// keeps them equal.
const GUIDE: &str = r##"# Add tauri-plugin-connector to a Tauri v2 app

The dependency is optional and only compiled with the `dev-connector` Cargo feature, so release builds do not contain it. If the app already has the plugin, keep its feature names and only update the version. `tauri-connector doctor`, run in the project root, shows what is still missing.

## 1. Add the dependency

In `src-tauri/Cargo.toml`, add these lines to the tables you already have:

```toml
[dependencies]
tauri-plugin-connector = { version = "{version}", optional = true }

[features]
dev-connector = ["dep:tauri-plugin-connector"]
```

## 2. Register the plugin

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

## 3. Allow the connector's commands

Create `src-tauri/capabilities-dev/dev-connector.json`. Keep it out of `src-tauri/capabilities/`, which Tauri loads into every build.

```json
{
  "$schema": "../gen/schemas/desktop-schema.json",
  "identifier": "dev-connector",
  "description": "Development only: lets the page report to tauri-plugin-connector",
  "windows": ["*"],
  "permissions": ["connector:default"]
}
```

The connector does not need `withGlobalTauri`.

## 4. Add a dev script

In `package.json`:

```json
{
  "scripts": {
    "tauri:dev": "tauri dev --features dev-connector"
  }
}
```

Start the app with it, or with `cargo tauri dev --features dev-connector`. Plain `tauri dev` leaves the connector out.

## 5. Connect an MCP client

The running app is an MCP server. In `.mcp.json` in the project root:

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

`"type": "http"` is required: Claude Code skips an entry with a `url` but no `type`. A second app takes the next free port; `tauri-connector status` shows it.

The standalone server finds the running app by itself, starts without it and reconnects after it restarts:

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

`--project` is optional and selects one of several running apps.
"##;

#[cfg(test)]
mod tests {
    use super::*;

    fn code_blocks(markdown: &str) -> Vec<&str> {
        markdown
            .split("\n```")
            .skip(1)
            .step_by(2)
            .map(|block| block.split_once('\n').unwrap().1)
            .collect()
    }

    #[test]
    fn code_blocks_are_those_of_the_setup_document() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../skill/SETUP.md");
        // Git can check the file out with other line ends.
        let document = std::fs::read_to_string(path)
            .expect("skill/SETUP.md is readable (run this test from the workspace)")
            .replace("\r\n", "\n");
        let documented = code_blocks(&document);
        let guide = instructions(env!("CARGO_PKG_VERSION"));
        let blocks = code_blocks(&guide);
        assert_eq!(blocks.len(), 6);
        for block in blocks {
            assert!(
                documented.contains(&block),
                "skill/SETUP.md has no code block equal to this one in setup.rs:\n{block}"
            );
        }
    }

    #[test]
    fn the_guide_is_complete_and_current() {
        let guide = instructions("9.8.7");
        assert!(
            guide.contains(r#"tauri-plugin-connector = { version = "9.8.7", optional = true }"#)
        );
        assert!(!guide.contains("{version}"));
        assert!(guide.contains(r#"dev-connector = ["dep:tauri-plugin-connector"]"#));
        // Relative to the source file, a path fits only files directly in `src/`.
        assert!(!guide.contains(r#"include_str!("."#));
        let urls = guide.matches(r#""url": "#).count();
        assert!(urls > 0);
        assert_eq!(guide.matches("\"type\": \"http\",\n").count(), urls);
    }
}
