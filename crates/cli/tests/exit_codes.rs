//! Exit codes of the built CLI: 0 when a command worked, 1 when it failed and
//! 2 for wrong usage and for a picker or workflow that is still going. The
//! commands that act on a page are in `page_commands.rs`.

mod support;

use serde_json::{json, Value};
use support::{FakePlugin, Reply, INSTANCE};

/// A command line, the request it makes and an answer that means success.
type Row = (&'static [&'static str], &'static str, Value);

/// Every command that needs the app, apart from the picker, whose answers mean
/// more than success and failure.
fn app_commands() -> Vec<Row> {
    let image = json!({"base64": "iVBORw0KGgo=", "mimeType": "image/png"});
    let done = json!({"status": "completed"});
    vec![
        (&["windows"], "window_list", json!({"windows": []})),
        (&["windows", "list"], "window_list", json!({"windows": []})),
        (
            &["windows", "focus"],
            "window_focus",
            json!({"focused": true}),
        ),
        (
            &["resize", "800", "600"],
            "window_resize",
            json!({"resized": true}),
        ),
        (&["state"], "backend_state", json!({"app": {}})),
        (&["bridge"], "bridge_status", json!({"clients": []})),
        (
            &["runtime-health"],
            "runtime_health",
            json!({"healthy": true}),
        ),
        (&["logs"], "console_logs", json!({"logs": []})),
        (&["runtime"], "runtime_get_captured", json!({"entries": []})),
        (&["clear", "all"], "clear_logs", json!({"cleared": true})),
        (
            &["ipc", "exec", "greet"],
            "ipc_execute_command",
            json!("hello"),
        ),
        (
            &["ipc", "monitor"],
            "ipc_monitor",
            json!({"monitoring": true}),
        ),
        (
            &["ipc", "unmonitor"],
            "ipc_monitor",
            json!({"monitoring": false}),
        ),
        (
            &["ipc", "captured"],
            "ipc_get_captured",
            json!({"events": []}),
        ),
        (
            &["ipc", "capture", "start"],
            "ipc_capture",
            json!({"active": true}),
        ),
        (
            &["ipc", "capture", "status", "c"],
            "ipc_capture",
            json!({"active": true}),
        ),
        (
            &["ipc", "capture", "stop", "c"],
            "ipc_capture",
            json!({"active": false}),
        ),
        (&["ipc", "query", "c"], "ipc_query", json!({"events": []})),
        (
            &["emit", "saved"],
            "ipc_emit_event",
            json!({"emitted": "saved"}),
        ),
        (
            &["events", "listen", "saved"],
            "ipc_listen",
            json!({"listening": true}),
        ),
        (
            &["events", "captured"],
            "event_get_captured",
            json!({"entries": []}),
        ),
        (
            &["events", "stop"],
            "ipc_listen",
            json!({"listening": false}),
        ),
        (
            &["act", "click", "#a"],
            "webview_act_and_verify",
            json!({"ok": true}),
        ),
        (&["debug", "mark"], "debug_mark", json!({"markId": "m"})),
        (
            &["debug", "snapshot"],
            "debug_snapshot",
            json!({"windowId": "main"}),
        ),
        (
            &["artifacts", "list"],
            "artifact_list",
            json!({"artifacts": []}),
        ),
        (
            &["artifacts", "show", "a"],
            "artifact_read",
            json!({"path": "a.png"}),
        ),
        (
            &["artifacts", "prune"],
            "artifact_prune",
            json!({"removed": 0}),
        ),
        (
            &["artifacts", "compare", "a", "b"],
            "artifact_compare",
            json!({"passed": true}),
        ),
        (&["resources"], "resources", json!({"quarantined": []})),
        (
            &["resources", "list"],
            "resources",
            json!({"quarantined": []}),
        ),
        (
            &["resources", "release", "--all"],
            "resources",
            json!({"released": []}),
        ),
        (
            &["workflow", "capabilities"],
            "workflow_capabilities",
            json!({"actions": []}),
        ),
        (&["workflow", "run", "{}"], "workflow_run", done.clone()),
        (&["workflow", "get", "run-1"], "workflow_get", done.clone()),
        (
            &["workflow", "cancel", "run-1", "--app-instance-id", INSTANCE],
            "workflow_cancel",
            done.clone(),
        ),
        (
            &[
                "workflow",
                "resume",
                "run-1",
                "--expected-revision",
                "1",
                "--checkpoint-id",
                "c",
                "--intent",
                "continue",
                "--app-instance-id",
                INSTANCE,
            ],
            "workflow_resume",
            done,
        ),
        (&["eval", "1"], "execute_js", json!(1)),
        (
            &["eval", "1", "--bring-to-front"],
            "window_focus",
            json!({"focused": true}),
        ),
        (
            &["screenshot", "--source", "auto"],
            "webview_screenshot",
            image.clone(),
        ),
        (&["screenshot", "--annotate"], "screenshot", image),
    ]
}

/// The command or service operation a request is about.
fn name(command: &Value) -> &str {
    let name = command["operation"].as_str().or(command["type"].as_str());
    name.unwrap_or_default()
}

/// A plugin that gives `answer` to one request and works otherwise.
fn plugin(
    request: &'static str,
    answer: impl Fn(&Value) -> Reply + Send + Sync + 'static,
) -> FakePlugin {
    FakePlugin::start(move |command| match name(command) {
        name if name == request => Some(answer(command)),
        "execute_js" => Some(json!(1).into()),
        _ => None,
    })
}

#[test]
fn a_command_that_worked_exits_zero() {
    for (args, request, result) in app_commands() {
        let plugin = plugin(request, move |_| result.clone().into());
        let run = plugin.cli(args);
        assert_eq!(run.code, 0, "{args:?}: {run:?}");
        assert_eq!(plugin.received_of(request).len(), 1, "{args:?}");
    }
}

#[test]
fn a_command_the_app_failed_exits_one_and_says_why() {
    for (args, request, _) in app_commands() {
        let plugin = plugin(request, |command| {
            let (code, message) = ("execution_failed", "the disk is full");
            // The services answer with a JSON object in the error text.
            match command["type"].as_str() {
                Some("inspection" | "workflow") => {
                    Reply::Error(json!({"code": code, "message": message}).to_string())
                }
                _ => Reply::failed(code, message),
            }
        });
        let run = plugin.cli(args);
        assert_eq!((run.code, &*run.stdout), (1, ""), "{args:?}: {run:?}");
        assert!(run.stderr.starts_with("Error: "), "{args:?}: {run:?}");
        assert!(run.stderr.contains("the disk is full"), "{args:?}: {run:?}");
    }
}

#[test]
fn a_command_whose_connection_drops_exits_one() {
    for (args, request, _) in app_commands() {
        let plugin = plugin(request, |_| Reply::Drop);
        let run = plugin.cli(args);
        assert_eq!((run.code, &*run.stdout), (1, ""), "{args:?}: {run:?}");
        assert!(run.stderr.contains("onnection"), "{args:?}: {run:?}");
    }
}

#[test]
fn status_omits_exited_processes_but_keeps_a_live_pid_with_a_refused_port() {
    let plugin = FakePlugin::start(|_| None);
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--list")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    child.wait().unwrap();
    let target = plugin.dir().join("target");
    std::fs::create_dir_all(&target).unwrap();
    let live = std::process::id();
    for (pid, file) in [
        (child.id(), ".connector.json".to_string()),
        (live, format!(".connector-{live}.json")),
    ] {
        std::fs::write(
            target.join(file),
            json!({"pid":pid,"ws_port":1}).to_string(),
        )
        .unwrap();
    }
    let run = plugin.cli(&["status", "--json"]);
    let result = run.json();
    let rows = result["instances"].as_array().unwrap();
    let listed = |pid| {
        rows.iter()
            .any(|row| row["instance"]["pid"] == pid && row["instance"]["ws_port"] == 1)
    };
    assert!(!listed(child.id()), "{run:?}");
    assert!(listed(live), "{run:?}");
    assert!(target.join(format!(".connector-{live}.json")).exists());
}

#[test]
fn a_command_without_an_app_exits_one() {
    let plugin = FakePlugin::start(|_| None);
    // Nothing answers on this port.
    let nowhere = &["--host", "127.0.0.1", "--port", "1"][..];
    let page: &[&str] = &["click", "#a"];
    let local: &[&[&str]] = &[&["snapshots", "list"], &["snapshots", "read", "abc"]];
    let commands = app_commands().into_iter().map(|(args, ..)| args);
    for args in commands.chain([page]).chain(local.iter().copied()) {
        let run = support::run(plugin.bare_command(&[nowhere, args].concat()));
        assert_eq!((run.code, &*run.stdout), (1, ""), "{args:?}: {run:?}");
        assert!(run.stderr.starts_with("Error: "), "{args:?}: {run:?}");
    }

    // `status` still prints what it knows.
    let status = support::run(plugin.bare_command(&[nowhere, &["status", "--json"]].concat()));
    assert_eq!(status.code, 1, "{status:?}");
    assert!(status.json()["resolved"].is_null(), "{status:?}");
}

#[test]
fn a_picker_that_waits_exits_two() {
    let start = &["picker", "start"][..];
    let get = &["picker", "get", "p"][..];
    let cancel = &["picker", "cancel", "p"][..];
    let convenience = &["select-element"][..];
    for (args, status, code) in [
        (start, "awaiting_selection", 2),
        (start, "failed", 1),
        (get, "awaiting_selection", 2),
        (get, "selected", 0),
        (get, "cancelled", 1),
        (get, "expired", 1),
        (cancel, "cancelled", 0),
        (cancel, "selected", 0),
        (convenience, "selected", 0),
        (convenience, "awaiting_selection", 2),
        (convenience, "expired", 1),
    ] {
        let plugin = plugin("webview_select_element", move |_| {
            json!({"pickerId": "p", "status": status}).into()
        });
        let run = plugin.cli(args);
        assert_eq!(run.code, code, "{args:?} {status}: {run:?}");
        assert_eq!(run.json()["status"], status, "{args:?}");
    }

    // A failed call is JSON on stdout too, for scripts that wait for a picker.
    for args in [start, get, cancel, convenience] {
        let plugin = plugin("webview_select_element", |_| {
            Reply::Error(json!({"code": "picker_not_found", "message": "gone"}).to_string())
        });
        let run = plugin.cli(args);
        assert_eq!(run.code, 1, "{args:?}: {run:?}");
        assert_eq!(run.json()["code"], "picker_not_found", "{args:?}");
        assert!(run.stderr.contains("gone"), "{args:?}: {run:?}");
    }
}

#[test]
fn a_workflow_exits_with_its_verdict() {
    for (report, code) in [
        (json!({"status": "completed", "goalStatus": "passed"}), 0),
        (json!({"status": "completed", "goalStatus": "failed"}), 1),
        (json!({"status": "failed"}), 1),
        (json!({"status": "cancelled"}), 1),
        (json!({"status": "running"}), 2),
        (json!({"status": "paused"}), 2),
    ] {
        for (args, request) in [
            (["workflow", "run", "{}"], "workflow_run"),
            (["workflow", "get", "run-1"], "workflow_get"),
        ] {
            let answer = report.clone();
            let plugin = plugin(request, move |_| answer.clone().into());
            let run = plugin.cli(&args);
            assert_eq!(run.code, code, "{args:?} {report}: {run:?}");
            assert_eq!(run.json(), report);
        }
    }
}

#[test]
fn a_batch_with_a_failed_action_prints_its_report_and_exits_one() {
    let plugin = plugin("debug_mark", |command| match command["label"].as_str() {
        Some("bad") => Reply::failed("execution_failed", "no mark"),
        _ => json!({"markId": "m"}).into(),
    });
    let mark = |label: &str| json!({"tool": "debug_mark", "args": {"label": label}});
    for (actions, code) in [
        (json!([mark("good")]), 0),
        (json!([mark("good"), mark("bad"), mark("good")]), 1),
        (json!([{"tool": "no_such_tool"}]), 1),
    ] {
        let run = plugin.cli(&["batch", &actions.to_string()]);
        assert_eq!(run.code, code, "{actions}: {run:?}");
        assert_eq!(run.json()["ok"], code == 0, "{run:?}");
    }
    // An action that failed stops the batch.
    assert_eq!(plugin.received_of("debug_mark").len(), 3);

    for spec in ["{not json", "no-such-file.json", "[]"] {
        let run = plugin.cli(&["batch", spec]);
        assert_eq!((run.code, &*run.stdout), (1, ""), "{spec}: {run:?}");
    }
    assert_eq!(plugin.received_of("debug_mark").len(), 3);
}

#[test]
fn a_value_no_app_accepts_exits_two_and_is_not_sent() {
    let plugin = FakePlugin::start(|_| None);
    for args in [
        &["scroll", "dwon"][..],
        &["get", "colour", "#a"],
        &["find", "#a", "--strategy", "magic"],
        &["snapshot", "--mode", "everything"],
        &["snapshot", "--time-budget-ms", "0"],
        &["snapshot", "--time-budget-ms", "10001"],
        &["wait", "--load-state", "networkidle"],
        &["wait", "#a", "--state", "gone"],
        &["drag", "#a", "#b", "--strategy", "html5"],
        &["screenshot", "--format", "gif"],
        &["screenshot", "--quality", "0"],
        &["screenshot", "--quality", "101"],
        &["screenshot", "--max-width", "0"],
        &["logs", "--level", "loud"],
        &["logs", "--level", "warn,loud"],
        &["logs", "--level", ""],
        &["logs", "--level", " , "],
        &["logs", "--previous", "--since-mark", "m"],
        &["runtime", "--level", "loud"],
        &["runtime", "--kind", "weather"],
        &["runtime", "--kind", ","],
        &["clear", "everything"],
        &["ipc", "exec", "greet", "--timeout", "0"],
        &["ipc", "exec", "greet", "--timeout", "600001"],
        &["events", "listen"],
        &["events", "listen", " , "],
        &["ipc", "capture", "start", "--commands", ","],
        &["workflow", "get", "run-1", "--include", ""],
        &["workflow", "run", "{}", "--wait-ms", "30001"],
        &["runtime-health", "--depth", "abyss"],
        &["no-such-command"],
    ] {
        let run = plugin.cli(args);
        assert_eq!((run.code, &*run.stdout), (2, ""), "{args:?}: {run:?}");
        assert!(run.stderr.starts_with("error: "), "{args:?}: {run:?}");
    }
    // These depend on more than one argument.
    for args in [
        &["resources", "release"][..],
        &["resources", "release", "req-1", "--all"],
        &["get", "attr", "#a"],
        &["ipc", "exec", "greet", "--args", "{not json"],
        &["emit", "saved", "--payload", "{not json"],
        &["eval", " "],
    ] {
        let run = plugin.cli(args);
        assert_eq!((run.code, &*run.stdout), (1, ""), "{args:?}: {run:?}");
    }
    let mut received = plugin.received();
    received.retain(|command| command["operation"] != "app_identity");
    assert!(received.is_empty(), "{received:?}");
}

#[test]
fn an_app_that_does_not_say_who_it_is_has_no_identity() {
    let plugin = plugin("app_identity", |_| {
        Reply::Error(json!({"code": "unauthorized", "message": "token"}).to_string())
    });
    let run = plugin.cli(&["identity"]);
    assert_eq!((run.code, &*run.stdout), (1, ""), "{run:?}");
    assert!(run.stderr.contains("unauthorized"), "{run:?}");

    let run = FakePlugin::start(|_| None).cli(&["identity"]);
    assert_eq!(run.code, 0, "{run:?}");
    assert_eq!(run.json()["appInstanceId"], INSTANCE);
}

#[test]
fn commands_that_need_no_app_have_exit_codes_too() {
    let plugin = FakePlugin::start(|_| None);
    for (args, code) in [
        (&["skills", "list"][..], 0),
        (&["skills", "get", "tauri-connector"], 0),
        (&["skills", "get", "no-such-doc"], 1),
        (&["skills", "path", "no-such-doc"], 1),
        (&["examples"], 0),
        (&["--version"], 0),
        (&["hook", "install"], 0),
        (&["hook", "remove"], 0),
    ] {
        let run = support::run(plugin.bare_command(args));
        assert_eq!(run.code, code, "{args:?}: {run:?}");
        assert_eq!(run.stdout.is_empty(), code == 1, "{args:?}: {run:?}");
        assert_eq!(run.stderr.is_empty(), code == 0, "{args:?}: {run:?}");
    }

    // A project without the plugin, and settings that cannot be read.
    for (file, text) in [
        ("src-tauri/Cargo.toml", "[dependencies]\ntauri = \"2\"\n"),
        ("src-tauri/tauri.conf.json", "{}"),
        (".claude/settings.local.json", "{not json"),
    ] {
        let file = plugin.dir().join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    for args in [&["hook", "install"][..], &["doctor", "--no-runtime"]] {
        let run = support::run(plugin.bare_command(args));
        assert_eq!(run.code, 1, "{args:?}: {run:?}");
    }
    assert!(plugin.received().is_empty());
}

/// The commands that `args` contains, by its help: `ipc capture start`. One
/// that contains none is listed itself.
fn commands_of(plugin: &FakePlugin, args: &[&str], found: &mut Vec<String>) {
    let help = support::run(plugin.bare_command(&[args, &["--help"]].concat())).stdout;
    let Some((_, commands)) = help.split_once("\nCommands:\n") else {
        assert!(help.contains("Usage: "), "{args:?} has no help: {help}");
        return found.push(args.join(" "));
    };
    let (commands, _) = commands.split_once("\n\n").unwrap();
    for line in commands.lines() {
        let line = line.strip_prefix("  ").unwrap_or_default();
        let name = line.split(' ').next().unwrap_or_default();
        // A long description goes on in the next line. `help` is clap's.
        if !name.is_empty() && name != "help" {
            commands_of(plugin, &[args, &[name]].concat(), found);
        }
    }
}

#[test]
fn every_command_has_a_test_of_its_exit_code() {
    let page = [
        "snapshot",
        "click",
        "dblclick",
        "hover",
        "drag",
        "focus",
        "fill",
        "type",
        "check",
        "uncheck",
        "select",
        "scroll",
        "scrollintoview",
        "press",
        "get",
        "wait",
        "locator",
        "dom",
        "find",
        "pointed",
    ];
    let here = [
        "picker start",
        "picker get",
        "picker cancel",
        "select-element",
        "batch",
        "identity",
        "status",
        "snapshots list",
        "snapshots read",
        "doctor",
        "skills list",
        "skills get",
        "skills path",
        "hook install",
        "hook remove",
        "examples",
    ];
    // It needs the network.
    let untested = ["update"];
    let rows = app_commands();
    let is_in_a_row = |command: &str| {
        let words: Vec<&str> = command.split(' ').collect();
        rows.iter().any(|(args, ..)| args.starts_with(&words))
    };

    let plugin = FakePlugin::start(|_| None);
    let mut commands = Vec::new();
    commands_of(&plugin, &[], &mut commands);
    assert!(commands.len() > 60, "{commands:?}");
    for command in &commands {
        let listed = [&page[..], &here, &untested]
            .iter()
            .any(|list| list.contains(&command.as_str()));
        assert!(
            listed || is_in_a_row(command),
            "`{command}` is in no table here or in page_commands.rs"
        );
    }
}
