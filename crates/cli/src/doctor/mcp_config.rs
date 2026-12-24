//! How MCP clients are told to reach the connector: `.mcp.json` of the
//! project and the `~/.claude.json` of Claude Code.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use connector_client::ports;

use super::project::{repository, without_password};
use super::{indent_snippet, Check};

/// A server entry that leads to the connector.
pub(super) struct Entry {
    /// The file it is in, as shown to the user.
    place: String,
    name: String,
    value: Value,
}

/// What the config files say.
#[derive(Default)]
pub(super) struct Clients {
    /// In the order Claude Code prefers them.
    entries: Vec<Entry>,
    /// Files that are not JSON, with the error.
    broken: Vec<(String, String)>,
}

impl Clients {
    /// Read the files that apply in `cwd`, a directory of the project at
    /// `root`.
    pub(super) fn read(cwd: &Path, root: &Path) -> Self {
        let home = std::env::home_dir();
        let config = match std::env::var_os("CLAUDE_CONFIG_DIR") {
            Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
            _ => home.clone(),
        };
        let config = config.map(|dir| dir.join(".claude.json"));
        Self::from_files(cwd, root, config.as_deref(), home.as_deref())
    }

    fn from_files(cwd: &Path, root: &Path, config: Option<&Path>, home: Option<&Path>) -> Self {
        let mut dirs: Vec<&Path> = Vec::new();
        for dir in [cwd, root] {
            let top = repository(dir);
            for dir in dir.ancestors().take_while(|dir| dir.starts_with(top)) {
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
        }
        let mut clients = Self::default();
        let user = config.and_then(|path| {
            let place = match home.and_then(|home| path.strip_prefix(home).ok()) {
                Some(path) => Path::new("~").join(path).display().to_string(),
                None => path.display().to_string(),
            };
            Some((clients.load(path, &place)?, place))
        });
        // Entries for one project win over the shared `.mcp.json`, and that
        // over entries for every project.
        if let Some((user, place)) = &user {
            let slashes = |path: &str| path.replace('\\', "/");
            for (path, project) in user["projects"].as_object().into_iter().flatten() {
                let applies = |dir: &&Path| slashes(&dir.display().to_string()) == slashes(path);
                if dirs.iter().any(applies) {
                    clients.add(project, &format!("{place} (this project)"));
                }
            }
        }
        for dir in &dirs {
            let path = dir.join(".mcp.json");
            let place = path.strip_prefix(cwd).or_else(|_| path.strip_prefix(root));
            let place = place.unwrap_or(&path).display().to_string();
            if let Some(file) = clients.load(&path, &place) {
                clients.add(&file, &place);
            }
        }
        if let Some((user, place)) = &user {
            clients.add(user, place);
        }
        clients
    }

    fn load(&mut self, path: &Path, place: &str) -> Option<Value> {
        let text = fs::read_to_string(path).ok()?;
        match serde_json::from_str(text.trim_start_matches('\u{feff}')) {
            Ok(value) => Some(value),
            Err(error) => {
                self.broken.push((place.to_string(), error.to_string()));
                None
            }
        }
    }

    fn add(&mut self, config: &Value, place: &str) {
        let servers = config.get("mcpServers").and_then(Value::as_object);
        for (name, value) in servers.into_iter().flatten() {
            if is_connector(name, value) {
                self.entries.push(Entry {
                    place: place.to_string(),
                    name: name.clone(),
                    value: value.clone(),
                });
            }
        }
    }

    /// One check per entry and broken file. `mcp_port` is the port the app
    /// serves, for the snippets.
    pub(super) fn checks(&self, mcp_port: u16) -> Vec<Check> {
        let mut checks: Vec<Check> = self
            .broken
            .iter()
            .map(|(place, error)| {
                Check::warn(
                    format!("{place} is not valid JSON"),
                    format!("fix the syntax error in {place}; MCP clients skip the whole file"),
                )
                .with_detail(error.clone())
            })
            .collect();
        checks.extend(self.entries.iter().map(|entry| entry.check(mcp_port)));
        if checks.is_empty() {
            checks.push(Check::info(
                "No MCP client is configured for the connector (optional)",
                format!(
                    "for Claude Code, add this to .mcp.json in the project root:\n{}",
                    mcp_json_snippet(mcp_port)
                ),
            ));
        }
        checks
    }

    /// Ports of this machine that the entries in effect point at, with the
    /// file that says so.
    pub(super) fn ports(&self) -> Vec<(&str, u16)> {
        let mut names = Vec::new();
        let mut found = Vec::new();
        for entry in &self.entries {
            if !names.contains(&&entry.name) {
                names.push(&entry.name);
                let port = loopback_url_port(&expand(entry.url()));
                found.extend(port.map(|port| (entry.place.as_str(), port)));
            }
        }
        found
    }
}

/// Whether a server entry is meant to be the connector. A custom name counts
/// if the entry could be nothing else.
fn is_connector(name: &str, value: &Value) -> bool {
    let url = expand(value["url"].as_str().unwrap_or_default());
    let (start, end) = ports::DEFAULT_MCP_RANGE;
    let in_range = loopback_url_port(&url).is_some_and(|port| (start..=end).contains(&port));
    name.contains("tauri-connector")
        || matches!(program(value), "tauri-connector" | "tauri-connector-mcp")
        || (in_range && (name.contains("tauri") || name.contains("connector")))
}

/// The name of the program an entry starts, without its path.
fn program(value: &Value) -> &str {
    let command = value["command"].as_str().unwrap_or_default();
    let name = command.rsplit(['/', '\\']).next().unwrap_or(command);
    name.strip_suffix(".exe").unwrap_or(name)
}

impl Entry {
    fn url(&self) -> &str {
        self.value["url"].as_str().unwrap_or_default()
    }

    fn check(&self, mcp_port: u16) -> Check {
        let Self { place, name, value } = self;
        let url = self.url();
        if url.is_empty() {
            return match value["command"].as_str().unwrap_or_default() {
                "" => Check::warn(
                    format!("{place} `{name}` entry has no `url` or `command`"),
                    format!(
                        "replace it with:\n{}",
                        indent_snippet(&self.corrected(&default_url(mcp_port)))
                    ),
                ),
                command => Check::ok(format!("{place} registers {name} ({command})")),
            };
        }
        let expanded = expand(url);
        let path = expanded.split(['?', '#']).next().unwrap_or_default();
        let base = path.trim_end_matches('/');
        let kind = value["type"].as_str();
        if kind.is_some_and(|kind| kind.eq_ignore_ascii_case("sse")) || base.ends_with("/sse") {
            let old = url.trim_end_matches('/');
            let old = old.strip_suffix("/sse").unwrap_or(old);
            let url = format!("{}/mcp", old.strip_suffix("/mcp").unwrap_or(old));
            return Check::warn(
                format!("{place} uses the legacy SSE transport"),
                format!(
                    "the plugin serves Streamable HTTP on /mcp. Replace the `{name}` entry, then restart the MCP client:\n{}",
                    indent_snippet(&self.corrected(&url))
                ),
            );
        }
        if !base.ends_with("/mcp") {
            return Check::fail(
                format!("{place} URL does not target /mcp"),
                format!(
                    "the MCP server answers only on /mcp. Replace the `{name}` entry:\n{}",
                    indent_snippet(&self.corrected(&default_url(mcp_port)))
                ),
            );
        }
        match kind {
            Some("http" | "streamable-http") => {}
            Some(kind) => {
                return Check::warn(
                    format!("{place} `{name}` entry has the wrong type \"{kind}\""),
                    format!(
                        "the plugin serves Streamable HTTP. Replace the entry, then restart the MCP client:\n{}",
                        indent_snippet(&self.corrected(url))
                    ),
                )
            }
            None => {
                return Check::warn(
                    format!("{place} `{name}` entry has a `url` but no `type`, so Claude Code skips it"),
                    format!(
                        "add \"type\": \"http\" to the entry, then restart Claude Code:\n{}",
                        indent_snippet(&self.corrected(url))
                    ),
                )
            }
        }
        if !(path.starts_with("http://127.0.0.1:") || path.starts_with("http://localhost:")) {
            return Check::warn(
                format!("{place} URL is not loopback"),
                format!(
                    "use a loopback URL so MCP does not expose local app control outside this machine:\n{}",
                    indent_snippet(&self.corrected(&default_url(mcp_port)))
                ),
            );
        }
        Check::ok(format!(
            "{place} registers {name} ({})",
            without_password(url)
        ))
    }

    /// The entry with a type Claude Code accepts and `url`. Names its other
    /// fields but not their values: `headers` and `env` can hold keys, and
    /// doctor's output ends up in logs and in an agent's context.
    fn corrected(&self, url: &str) -> String {
        let entry = format!(
            r#"{}: {{ "type": "http", "url": {} }}"#,
            json!(self.name),
            json!(without_password(url))
        );
        let changed = ["type", "transport", "url", "command", "args"];
        let fields = self
            .value
            .as_object()
            .into_iter()
            .flat_map(|entry| entry.keys());
        let kept: Vec<&str> = fields
            .map(String::as_str)
            .filter(|field| !changed.contains(field))
            .collect();
        if kept.is_empty() {
            entry
        } else {
            format!("{entry}\nkeep its other fields: {}", kept.join(", "))
        }
    }
}

fn default_url(mcp_port: u16) -> String {
    format!("http://127.0.0.1:{mcp_port}/mcp")
}

/// The entry for the port the app actually uses, as in the setup guide.
pub(super) fn mcp_json_snippet(mcp_port: u16) -> String {
    format!(
        r#"{{
  "mcpServers": {{
    "tauri-connector": {{
      "type": "http",
      "url": "{}"
    }}
  }}
}}"#,
        default_url(mcp_port)
    )
}

/// Replace `${NAME}` and `${NAME:-default}` as Claude Code does. A variable
/// without a value stays.
fn expand(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("${") {
        out.push_str(before);
        let Some((variable, after)) = after.split_once('}') else {
            rest = &rest[before.len()..];
            break;
        };
        let (name, default) = match variable.split_once(":-") {
            Some((name, default)) => (name, Some(default.to_string())),
            None => (variable, None),
        };
        match std::env::var(name).ok().or(default) {
            Some(value) => out.push_str(&value),
            None => out.push_str(&format!("${{{variable}}}")),
        }
        rest = after;
    }
    out + rest
}

/// Port of a loopback `http://host:port/...` URL.
fn loopback_url_port(url: &str) -> Option<u16> {
    let rest = url
        .strip_prefix("http://127.0.0.1:")
        .or_else(|| url.strip_prefix("http://localhost:"))?;
    rest.split(['/', '?']).next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::super::project::tests::Fixture;
    use super::super::setup::SetupPattern;
    use super::super::{json_report, text_lines, Section, Status};
    use super::*;

    fn check(value: Value) -> Check {
        let entry = Entry {
            place: ".mcp.json".into(),
            name: "tauri-connector".into(),
            value,
        };
        entry.check(9557)
    }

    #[test]
    fn a_url_without_a_type_warns_with_the_corrected_entry() {
        let found = check(json!({ "url": "http://127.0.0.1:9601/mcp?tools=core" }));
        assert_eq!(found.status, Status::Warn);
        assert!(
            found.label.contains("Claude Code skips it"),
            "{}",
            found.label
        );
        let fix = found.fix.unwrap();
        assert!(
            fix.ends_with(
                r#""tauri-connector": { "type": "http", "url": "http://127.0.0.1:9601/mcp?tools=core" }"#
            ),
            "{fix}"
        );
        // A key Claude Code does not know is no type.
        let found = check(json!({ "transport": "http", "url": "http://127.0.0.1:9556/mcp" }));
        assert_eq!(found.status, Status::Warn);
        assert!(!found.fix.unwrap().contains("transport"));
        let found = check(json!({ "type": "stdio", "url": "http://127.0.0.1:9556/mcp" }));
        assert_eq!(found.status, Status::Warn);
        assert!(found.label.contains("wrong type"), "{}", found.label);
    }

    #[test]
    fn header_env_and_argument_values_are_not_shown() {
        let secret = "s3cr3t";
        let more = json!({ "headers": { "Authorization": secret }, "env": { "KEY": secret } });
        for entry in [
            json!({ "url": "http://127.0.0.1:9556/mcp" }),
            json!({ "url": "http://127.0.0.1:9556/sse" }),
            json!({ "type": "ws", "url": "http://127.0.0.1:9556/mcp" }),
            json!({ "url": format!("http://user:{secret}@localhost:9556/mcp") }),
            json!({ "type": "http", "url": format!("http://{secret}@localhost:9556/other") }),
            json!({ "type": "http", "url": "http://10.0.0.1:9556/mcp" }),
            json!({ "args": [secret] }),
            json!({ "command": "tauri-connector-mcp", "args": [secret] }),
        ] {
            let mut entry = entry;
            for (key, value) in more.as_object().unwrap() {
                entry[key] = value.clone();
            }
            let found = check(entry.clone());
            let needs_fix = found.fix.is_some();
            let sections = [Section {
                name: "Integration",
                checks: vec![found],
            }];
            let text = text_lines(&sections).join("\n");
            let json = json_report(&sections, SetupPattern::None, &Value::Null).to_string();
            for output in [text, json] {
                assert!(!output.contains(secret), "{entry}: {output}");
                assert_eq!(
                    output.contains("keep its other fields: env, headers"),
                    needs_fix,
                    "{entry}: {output}"
                );
            }
        }
    }

    #[test]
    fn what_an_entry_leads_to_is_shown_in_full() {
        for command in [
            "/opt/old/bin/tauri-connector-mcp",
            r"C:\old\tauri-connector-mcp.exe",
        ] {
            let found = check(json!({ "command": command, "args": ["--project", "x"] }));
            assert_eq!(
                found.label,
                format!(".mcp.json registers tauri-connector ({command})")
            );
        }
        let url = "http://127.0.0.1:9601/mcp?tools=core&more=1";
        let found = check(json!({ "type": "http", "url": url }));
        assert_eq!(
            found.label,
            format!(".mcp.json registers tauri-connector ({url})")
        );
        assert!(check(json!({ "url": url })).fix.unwrap().contains(url));
    }

    #[test]
    fn a_syntax_error_names_the_file_and_the_place() {
        let fixture = Fixture::new(
            "mcp-broken",
            &[(".mcp.json", "{\n  \"mcpServers\": {\n    \"a\" {}\n  }\n}")],
        );
        let checks = Clients::from_files(&fixture.0, &fixture.0, None, None).checks(9556);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].label, ".mcp.json is not valid JSON");
        assert_eq!(
            checks[0].detail.as_deref(),
            Some("expected `:` at line 3 column 9")
        );
    }

    #[test]
    fn entries_that_work_pass() {
        for value in [
            json!({ "type": "http", "url": "http://127.0.0.1:9556/mcp" }),
            json!({ "type": "streamable-http", "url": "http://localhost:9556/mcp/" }),
            json!({ "type": "http", "url": "http://127.0.0.1:9556/mcp?tools=core" }),
            json!({ "type": "http", "url": "http://127.0.0.1:${TC_DOCTOR_UNSET:-9556}/mcp" }),
            json!({ "command": "tauri-connector-mcp", "args": ["--project", "x"] }),
        ] {
            let found = check(value.clone());
            assert_eq!(found.status, Status::Ok, "{value}: {}", found.label);
        }
    }

    #[test]
    fn other_mistakes_name_the_port_the_app_serves() {
        let found = check(json!({ "type": "http", "url": "http://127.0.0.1:9556/message" }));
        assert_eq!(found.status, Status::Fail);
        assert!(found
            .fix
            .unwrap()
            .contains(r#""url": "http://127.0.0.1:9557/mcp""#));
        let found = check(json!({}));
        assert_eq!(found.status, Status::Warn);
        assert!(found
            .fix
            .unwrap()
            .contains(r#""type": "http", "url": "http://127.0.0.1:9557/mcp""#));
        let found = check(json!({ "type": "http", "url": "http://192.168.0.2:9556/mcp" }));
        assert_eq!(found.status, Status::Warn);
        assert!(found.label.contains("not loopback"), "{}", found.label);

        let found = Clients::default().checks(9557);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].status, Status::Info);
        let snippet = found[0].detail.clone().unwrap();
        let snippet = &snippet[snippet.find('{').unwrap()..];
        assert_eq!(
            serde_json::from_str::<Value>(snippet).unwrap(),
            json!({ "mcpServers": { "tauri-connector": { "type": "http", "url": "http://127.0.0.1:9557/mcp" } } })
        );
    }

    #[test]
    fn the_legacy_sse_transport_is_replaced() {
        for (value, url) in [
            (
                json!({ "type": "sse", "url": "http://127.0.0.1:9556/mcp" }),
                "http://127.0.0.1:9556/mcp",
            ),
            (
                json!({ "url": "http://127.0.0.1:9600/sse" }),
                "http://127.0.0.1:9600/mcp",
            ),
            (
                json!({ "type": "SSE", "url": "http://127.0.0.1:9600/sse/" }),
                "http://127.0.0.1:9600/mcp",
            ),
        ] {
            let found = check(value.clone());
            assert_eq!(found.status, Status::Warn, "{value}");
            assert!(found.label.contains("legacy SSE"), "{}", found.label);
            let fix = found.fix.unwrap();
            assert!(
                fix.contains(&format!(r#""type": "http", "url": "{url}""#)),
                "{fix}"
            );
        }
    }

    #[test]
    fn project_and_user_files_are_read_in_order_of_precedence() {
        let entry = |port: u16| json!({ "url": format!("http://127.0.0.1:{port}/mcp") });
        let fixture = Fixture::new("mcp-files", &[("apps/main/src/x", "")]);
        let root = fixture.0.join("apps").join("main");
        let config = json!({
            "mcpServers": { "tauri-connector": entry(9558), "my-tauri": entry(9559), "github": { "url": "x" } },
            "projects": {
                fixture.0.display().to_string(): { "mcpServers": { "local": { "command": "/bin/tauri-connector-mcp" } } },
                "/elsewhere": { "mcpServers": { "tauri-connector": entry(9560) } },
            },
        });
        fixture.write("home/.claude.json", &config.to_string());
        let shared = json!({ "mcpServers": { "tauri-connector": entry(9557) } });
        fixture.write("apps/main/.mcp.json", &format!("\u{feff}{shared}"));
        fixture.write(".mcp.json", "{ broken");
        let home = fixture.0.join("home");
        let clients = Clients::from_files(
            &root.join("src"),
            &root,
            Some(&home.join(".claude.json")),
            Some(&home),
        );
        let user = Path::new("~").join(".claude.json").display().to_string();
        let places: Vec<_> = clients
            .entries
            .iter()
            .map(|entry| (entry.place.clone(), entry.name.as_str()))
            .collect();
        assert_eq!(
            places,
            [
                (format!("{user} (this project)"), "local"),
                (".mcp.json".to_string(), "tauri-connector"),
                (user.clone(), "my-tauri"),
                (user.clone(), "tauri-connector"),
            ]
        );
        // The user's entry of the same name is not in effect here.
        assert_eq!(
            clients.ports(),
            [(".mcp.json", 9557), (user.as_str(), 9559)]
        );
        let checks = clients.checks(9556);
        assert_eq!(checks.len(), 5);
        assert!(
            checks[0].label.contains("not valid JSON"),
            "{}",
            checks[0].label
        );
    }

    #[test]
    fn variables_are_expanded_as_claude_code_does() {
        assert_eq!(
            expand("a${TC_DOCTOR_UNSET:-b}c${TC_DOCTOR_UNSET}"),
            "abc${TC_DOCTOR_UNSET}"
        );
        assert_eq!(expand("no ${end"), "no ${end");
        assert_eq!(expand("${PATH}"), std::env::var("PATH").unwrap());
        assert_eq!(loopback_url_port("http://127.0.0.1:9556/mcp"), Some(9556));
        assert_eq!(loopback_url_port("http://localhost:9600"), Some(9600));
        assert_eq!(loopback_url_port("https://example.com/mcp"), None);
    }
}
