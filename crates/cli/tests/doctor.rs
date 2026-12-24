//! `doctor` of the built CLI: which app and which files it checks, what it
//! prints, and its exit code.

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use serde_json::{json, Value};
use support::{run, FakePlugin, Reply, Run, INSTANCE};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// An app that answers everything doctor asks for, changed by `change`. A
/// workflow holds its window, so nothing else is answered.
fn app(change: impl Fn(&str, &mut Value) + Send + Sync + 'static) -> FakePlugin {
    FakePlugin::start(move |command| {
        let name = command["operation"].as_str().or(command["type"].as_str())?;
        let mut answer = match name {
            "app_identity" => json!({
                "appInstanceId": INSTANCE,
                "appId": "dev.example.fake",
                "appName": "Fake",
                "pid": std::process::id(),
                "startedAt": 1,
                "inspectionProtocolVersion": 1,
                "pluginVersion": VERSION,
            }),
            "bridge_status" => json!({
                "bridge_port": 9300,
                "pluginVersion": VERSION,
                "inspectionProtocolVersion": 1,
                "clients": [{ "windowId": "main", "connected": true }],
                "pending": 0,
            }),
            _ => return Some(Reply::not_dispatched("resource_busy", "main is busy")),
        };
        change(name, &mut answer);
        Some(answer.into())
    })
}

/// The Tauri project whose app `plugin` plays, set up as the guide says. The
/// home folder is the one around it.
struct Project<'a> {
    plugin: &'a FakePlugin,
    root: PathBuf,
}

impl Project<'_> {
    fn of(plugin: &FakePlugin) -> Project<'_> {
        Self::at(plugin, "project")
    }

    /// In this folder below the home folder.
    fn at<'a>(plugin: &'a FakePlugin, dir: &str) -> Project<'a> {
        let root = plugin.dir().join(dir);
        let project = Project { plugin, root };
        let manifest = format!(
            r#"
[package]
name = "fake"
version = "0.1.0"

[dependencies]
tauri-plugin-connector = {{ version = "{VERSION}", optional = true }}

[features]
dev-connector = ["dep:tauri-plugin-connector"]
"#
        );
        for (path, text) in [
            (".git/HEAD", ""),
            (
                "package.json",
                r#"{
  "scripts": { "tauri:dev": "tauri dev --features dev-connector" },
  "devDependencies": { "@zumer/snapdom": "^2" }
}"#,
            ),
            ("src-tauri/Cargo.toml", &manifest),
            (
                "src-tauri/tauri.conf.json",
                r#"{ "identifier": "dev.example.fake" }"#,
            ),
            (
                "src-tauri/capabilities-dev/dev-connector.json",
                r#"{ "identifier": "dev-connector", "permissions": ["connector:default"] }"#,
            ),
            (
                "src-tauri/src/lib.rs",
                r#"
#[cfg(feature = "dev-connector")]
fn attach(builder: Builder) -> Builder {
    builder.plugin(tauri_plugin_connector::init()).setup(|app| {
        app.add_capability(include_str!("../capabilities-dev/dev-connector.json"))
    })
}
"#,
            ),
        ] {
            project.write(path, text);
        }
        project.record(json!({}));
        project
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// Leave the record of the running app, with `changes` to its fields.
    fn record(&self, changes: Value) {
        self.record_in("src-tauri/target", changes);
    }

    fn record_in(&self, target: &str, changes: Value) {
        let mut record = json!({
            "pid": std::process::id(),
            "ws_port": self.plugin.port,
            "mcp_port": null,
            "bridge_port": 9300,
            "app_name": "Fake",
            "app_id": "dev.example.fake",
            "app_instance_id": INSTANCE,
            "started_at": 1,
            "log_dir": self.plugin.app_dir(),
            "project_name": "project",
            "project_root": self.root,
        });
        let fields = record.as_object_mut().unwrap();
        fields.extend(changes.as_object().unwrap().clone());
        self.write(&format!("{target}/.connector.json"), &record.to_string());
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = self.plugin.bare_command(args);
        command
            .current_dir(&self.root)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("TAURI_APP_PATH");
        command
    }

    fn doctor(&self, args: &[&str]) -> Run {
        run(self.command(&[&["doctor"], args].concat()))
    }

    /// What `doctor --json` prints. The exit code must agree with it.
    fn report(&self, args: &[&str]) -> Report {
        let run = self.doctor(&[&["--json"], args].concat());
        let report = Report(run.json());
        let passed = report.with("fail").is_empty();
        assert_eq!(report.0["summary"]["passed"], passed, "{run:?}");
        assert_eq!(run.code, i32::from(!passed), "{run:?}");
        report
    }
}

struct Report(Value);

impl Report {
    fn checks(&self) -> impl Iterator<Item = &Value> {
        let sections = self.0["sections"].as_array().unwrap().iter();
        sections.flat_map(|section| section["checks"].as_array().unwrap())
    }

    /// The labels of the checks with this status.
    fn with(&self, status: &str) -> Vec<String> {
        self.checks()
            .filter(|check| check["status"] == status)
            .map(|check| check["label"].as_str().unwrap().replace('\\', "/"))
            .collect()
    }

    /// The status of the check whose label contains `label`.
    fn status(&self, label: &str) -> &str {
        let mut checks = self.checks();
        let check = checks.find(|check| check["label"].as_str().unwrap().contains(label));
        let check = check.unwrap_or_else(|| panic!("no check says {label:?}: {:#}", self.0));
        check["status"].as_str().unwrap()
    }

    /// The fix for the check whose label contains `label`.
    fn fix(&self, label: &str) -> &str {
        let mut fixes = self.0["fixes"].as_array().unwrap().iter();
        let fix = fixes.find(|fix| fix["label"].as_str().unwrap().contains(label));
        let fix = fix.unwrap_or_else(|| panic!("no fix for {label:?}: {:#}", self.0));
        fix["fix"].as_str().unwrap()
    }
}

#[test]
fn a_project_and_its_running_app_pass() {
    let plugin = app(|_, _| {});
    let project = Project::of(&plugin);
    let report = project.report(&[]);
    assert_eq!(report.with("fail"), [""; 0]);
    assert_eq!(report.with("warn"), [""; 0]);
    let asked = plugin.received().len();
    let names = ["app_identity", "ping", "bridge_status"];
    let known = names.iter().map(|name| plugin.received_of(name).len());
    assert_eq!(known.sum::<usize>(), asked, "{:?}", plugin.received());
    assert_eq!(report.0["fixes"], json!([]));
    assert_eq!(report.0["setup_pattern"], "feature-gated");
    let mut app = report.0["app"].clone();
    let root = app["project_root"].take();
    let same = |a: &Path, b: &Path| a.canonicalize().unwrap() == b.canonicalize().unwrap();
    assert!(same(Path::new(root.as_str().unwrap()), &project.root));
    assert_eq!(
        app,
        json!({
            "name": "Fake",
            "id": "dev.example.fake",
            "pid": std::process::id(),
            "project": "project",
            "project_root": null,
            "host": "127.0.0.1",
            "port": plugin.port,
            "mcp_port": null,
            "plugin_version": VERSION,
        })
    );

    let run = project.doctor(&[]);
    assert_eq!(run.code, 0, "{run:?}");
    let pid = std::process::id();
    for line in [
        format!("  ✓ App: Fake (dev.example.fake), pid {pid}\n"),
        format!("  ✓ Plugin version {VERSION} matches the CLI\n"),
        "All checks passed".to_string(),
    ] {
        assert!(run.stdout.contains(&line), "{line:?}: {}", run.stdout);
    }
    assert!(!run.stdout.contains("Fix:"), "{}", run.stdout);
}

#[test]
fn the_connection_flags_choose_the_app() {
    let plugin = app(|_, _| {});
    let other = app(|name, answer| {
        if name == "app_identity" {
            answer["appId"] = json!("dev.example.other");
            answer["appName"] = json!("Other");
            answer["appInstanceId"] = json!("other");
        }
    });
    let project = Project::of(&plugin);
    let port = other.port.to_string();
    let report = project.report(&["--port", &port]);
    assert_eq!(report.0["app"]["id"], "dev.example.other");
    let label = "App: Other (dev.example.other)";
    assert_eq!(report.status(label), "fail");
    assert!(report.fix(label).starts_with("drop the connection flags"));
    assert_eq!(other.received_of("bridge_status").len(), 1);
    assert_eq!(plugin.received_of("bridge_status").len(), 0);

    // A variable does the same.
    let mut command = project.command(&["doctor", "--json"]);
    command.env("TAURI_CONNECTOR_PORT", &port);
    let report = Report(run(command).json());
    assert_eq!(report.0["app"]["id"], "dev.example.other");
    assert!(report.fix(label).starts_with("unset TAURI_CONNECTOR_PORT"));
    assert_eq!(plugin.received_of("bridge_status").len(), 0);

    let report = project.report(&["--app-id", "dev.example.none"]);
    assert_eq!(report.0["app"], Value::Null);
    assert_eq!(
        report.with("fail"),
        ["No running app matches the connection flags"]
    );
}

/// Cargo builds every app of a workspace into one `target` folder. An app that
/// is started from there reports the workspace as its folder.
#[test]
fn a_neighbour_in_the_workspace_is_another_app() {
    let plugin = app(|_, _| {});
    let running = Project::at(&plugin, "workspace/apps/a");
    let project = Project::at(&plugin, "workspace/apps/b");
    let identifier = r#"{ "identifier": "dev.example.other" }"#;
    project.write("src-tauri/tauri.conf.json", identifier);
    for app in [&running, &project] {
        fs::remove_dir_all(app.root.join("src-tauri/target")).unwrap();
    }
    let workspace = Project {
        plugin: &plugin,
        root: plugin.dir().join("workspace"),
    };
    workspace.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"apps/*/src-tauri\"]",
    );
    workspace.record_in("target", json!({}));

    assert_eq!(running.report(&[]).with("fail"), [""; 0]);
    let report = project.report(&[]);
    assert_eq!(report.0["app"]["id"], "dev.example.fake");
    let pid = std::process::id();
    let label = format!("App: Fake (dev.example.fake), pid {pid} is not the app of this project");
    assert_eq!(report.with("fail"), [&*label]);
    let start = "start this project's app:\n  $ npm run tauri:dev";
    assert_eq!(report.fix(&label), start);
}

#[test]
fn a_flag_can_name_the_project_from_elsewhere() {
    let root = Arc::new(OnceLock::new());
    let known = root.clone();
    let plugin = app(move |name, answer| {
        if name == "app_identity" {
            answer["projectRoot"] = json!(known.get());
        }
    });
    let project = Project::of(&plugin);
    root.set(project.root.clone()).unwrap();
    let mut command = project.command(&["doctor", "--json", "--project"]);
    command.arg(&project.root).current_dir(plugin.dir());
    let run = run(command);
    assert_eq!(run.code, 0, "{run:?}");
    let report = Report(run.json());
    assert_eq!(report.with("warn"), [""; 0]);
    assert_eq!(report.0["app"]["id"], "dev.example.fake");
    assert_eq!(report.0["setup_pattern"], "feature-gated");
}

#[test]
fn a_plugin_without_a_version_does_not_match_the_cli() {
    let plugin = app(|_, answer| {
        answer.as_object_mut().unwrap().remove("pluginVersion");
    });
    let report = Project::of(&plugin).report(&[]);
    assert_eq!(report.with("warn"), ["Plugin version unknown"]);
    assert!(!report.0.to_string().contains("matches the CLI"));
    assert_eq!(report.0["app"]["plugin_version"], Value::Null);

    // One that hides who it is until it gets a token still tells its version.
    let plugin = FakePlugin::start(|command| {
        if command["operation"] == "app_identity" {
            let error = json!({ "code": "unauthorized", "message": "token" });
            return Some(Reply::Error(error.to_string()));
        }
        match command["type"].as_str()? {
            "bridge_status" => Some(json!({ "pluginVersion": "0.17.5", "clients": [{}] }).into()),
            _ => None,
        }
    });
    let port = plugin.port.to_string();
    let report = Project::of(&plugin).report(&["--port", &port]);
    assert_eq!(report.0["app"]["plugin_version"], "0.17.5");
    let warnings = report.with("warn");
    let old = |label: &&String| label.contains("0.17.5");
    assert!(warnings.iter().any(|label| old(&label)), "{warnings:?}");
}

#[test]
fn without_an_app_only_the_files_are_checked() {
    let plugin = app(|_, _| {});
    let project = Project::of(&plugin);
    fs::remove_file(project.root.join("src-tauri/target/.connector.json")).unwrap();
    // A port that no test listens on.
    let mut command = project.command(&["doctor", "--json"]);
    command.env("TAURI_CONNECTOR_PORT_RANGE", "1");
    let run = run(command);
    assert_eq!((run.code, &*run.stderr), (1, ""), "{run:?}");
    let report = Report(run.json());
    let label = "No running app with the connector found";
    assert_eq!(report.with("fail"), [label]);
    let start = "start the app with the connector in it:\n  $ npm run tauri:dev";
    assert_eq!(report.fix(label), start);
    assert_eq!(report.0["app"], Value::Null);

    let report = project.report(&["--no-runtime"]);
    let names: Vec<_> = report.0["sections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|section| section["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Environment", "Plugin Setup", "Integration"]);
    assert_eq!(report.with("fail"), [""; 0]);
    assert!(plugin.received().is_empty());
}

#[test]
fn a_record_that_cannot_be_used_fails() {
    let plugin = app(|_, _| {});
    let project = Project::of(&plugin);
    let report = project.report(&["--pid-file", "missing.json"]);
    let label = "PID file missing.json unreadable";
    assert_eq!(report.with("fail"), [label]);
    assert!(report.fix(label).contains("--pid-file"));

    project.record(json!({ "startup_error": "port 9555 is in use" }));
    let mut command = project.command(&["doctor", "--json"]);
    command.env("TAURI_CONNECTOR_PORT_RANGE", "1");
    let report = Report(run(command).json());
    assert_eq!(
        report.with("fail"),
        ["Connector did not start in the running app"]
    );
    assert!(report.0.to_string().contains("port 9555 is in use"));
}

#[test]
fn an_mcp_entry_without_a_type_is_shown_corrected() {
    let plugin = app(|_, _| {});
    let project = Project::of(&plugin);
    let entry = r#""tauri-connector": { "url": "http://127.0.0.1:9556/mcp" }"#;
    let config = format!(r#"{{ "mcpServers": {{ {entry} }} }}"#);
    let corrected = r#""tauri-connector": { "type": "http", "url": "http://127.0.0.1:9556/mcp" }"#;
    let user = project.root.with_file_name(".claude.json");
    let user_place = Path::new("~").join(".claude.json").display().to_string();
    for (file, place) in [
        (&project.root.join(".mcp.json"), ".mcp.json"),
        (&user, &user_place),
    ] {
        fs::write(file, &config).unwrap();
        let report = project.report(&["--no-runtime"]);
        let label = format!(
            "{place} `tauri-connector` entry has a `url` but no `type`, so Claude Code skips it"
        );
        assert_eq!(report.with("warn"), [label.replace('\\', "/")]);
        assert!(report.fix(&label).ends_with(corrected));
        // Nothing is broken, so doctor does not fail.
        let run = project.doctor(&["--no-runtime"]);
        assert_eq!(run.code, 0, "{run:?}");
        assert!(run.stdout.contains(corrected), "{}", run.stdout);

        fs::write(file, config.replace(entry, corrected)).unwrap();
        let report = project.report(&["--no-runtime"]);
        assert_eq!(report.with("warn"), [""; 0]);
        fs::remove_file(file).unwrap();
    }
}

#[test]
fn doctor_accepts_the_hook_that_hook_install_writes() {
    let plugin = app(|_, _| {});
    let project = Project::of(&plugin);
    let label = "Claude Code auto-detect hook";
    let status = || project.report(&["--no-runtime"]).status(label).to_string();
    let hook = |action| {
        let run = run(project.command(&["hook", action]));
        assert_eq!(run.code, 0, "{run:?}");
    };
    assert_eq!(status(), "info");
    hook("install");
    assert_eq!(status(), "ok");
    hook("remove");
    assert_eq!(status(), "info");

    // As 0.17.12 and older left it.
    hook("install");
    let settings = r#"{ "hooks": { "UserPromptSubmit": [
        { "matcher": "", "command": "bash .claude/hooks/tauri-connector-detect.sh" }
    ] } }"#;
    project.write(".claude/settings.local.json", settings);
    let report = project.report(&["--no-runtime"]);
    let warnings = report.with("warn");
    let ignored = "Claude Code ignores the auto-detect hook in .claude/settings.local.json";
    assert_eq!(warnings, [ignored]);
    assert_eq!(
        report.fix("Claude Code ignores"),
        "install it again:\n  $ tauri-connector hook install"
    );
    hook("install");
    assert_eq!(status(), "ok");
}

/// Agents that read an old copy use commands and answers as they were. One in
/// the project counts as well, and the repair brings the scripts too.
#[test]
fn an_old_copy_of_the_skill_is_installed_again() {
    let plugin = app(|_, _| {});
    let project = Project::of(&plugin);
    let home = Project {
        plugin: &plugin,
        root: plugin.dir().to_path_buf(),
    };
    for (folder, place, options) in [
        (&project, "this project", "-a claude-code -y"),
        (&home, "the home folder", "-g -a claude-code -y"),
    ] {
        let install = |version: &str| {
            let text = format!("---\nname: tauri-connector\nversion: {version}\n---\n");
            folder.write(".claude/skills/tauri-connector/SKILL.md", &text);
            project.report(&["--no-runtime"])
        };
        let report = install("0.17.9");
        let label =
            format!("The tauri-connector skill in {place} is older than this CLI ({VERSION})");
        assert_eq!(report.with("warn"), [&*label]);
        let command = format!("npx skills add dickwu/tauri-connector {options}");
        assert_eq!(
            report.fix(&label),
            format!("install it again, with its scripts:\n  $ {command}")
        );

        let report = install(VERSION);
        assert_eq!(report.with("warn"), [""; 0]);
        let label = "The installed tauri-connector skill matches this CLI";
        assert_eq!(report.status(label), "ok");
    }
}

#[test]
fn every_fix_is_in_the_json_once() {
    let plugin = app(|name, answer| {
        if name == "bridge_status" {
            answer["clients"] = json!([]);
        }
    });
    let project = Project::of(&plugin);
    project.write("src-tauri/src/lib.rs", "");
    project.write("src-tauri/capabilities-dev/dev-connector.json", "{}");
    project.write(
        ".mcp.json",
        r#"{ "mcpServers": { "tauri-connector": { "url": "http://127.0.0.1:9556/mcp" } } }"#,
    );
    let run = project.doctor(&["--json"]);
    let report = Report(run.json());
    let fixes = report.0["fixes"].as_array().unwrap();
    assert_eq!(
        fixes.len(),
        report.with("fail").len() + report.with("warn").len()
    );
    assert!(fixes.len() >= 4, "{fixes:#?}");
    for fix in fixes {
        let text = fix["fix"].to_string();
        assert_eq!(run.stdout.matches(&text).count(), 1, "{text}");
    }
}
