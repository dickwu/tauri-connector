//! Commands of the built CLI that talk to the app rather than to a page: what
//! they send, what they print, and what they refuse to send.

mod support;

use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use support::{older_plugin, run, FakePlugin, Reply, INSTANCE};

/// The first bytes of a PNG, and the same in base64.
const PNG: (&[u8], &str) = (b"\x89PNG\r\n\x1a\n", "iVBORw0KGgo=");

/// A current plugin and one of 0.17.12, which both answer `types`.
fn plugins(types: &'static [&'static str]) -> [FakePlugin; 2] {
    let answer = |command: &Value| {
        let known = types.contains(&command["type"].as_str()?);
        known.then(|| json!({"ok": true}).into())
    };
    [
        FakePlugin::start(answer),
        FakePlugin::start(move |command| older_plugin(command).or_else(|| answer(command))),
    ]
}

/// Run `args`, which have to work, and return the one command `name` they sent.
fn sent(plugin: &FakePlugin, args: &[&str], name: &str) -> Value {
    let before = plugin.received_of(name).len();
    let run = plugin.cli(args);
    assert_eq!(run.code, 0, "{args:?}: {run:?}");
    let mut commands = plugin.received_of(name).split_off(before);
    assert_eq!(commands.len(), 1, "{args:?}: {commands:?}");
    commands.remove(0)
}

/// Run `args`, which the app is too old for, and check that it only learns
/// that it was asked who it is.
fn assert_too_old(plugin: &FakePlugin, args: &[&str]) {
    let before = plugin.received().len();
    let run = plugin.cli(args);
    assert_eq!((run.code, &*run.stdout), (1, ""), "{args:?}: {run:?}");
    assert!(
        run.stderr.contains("newer than 0.17.12") && run.stderr.contains("which has 0.17.12"),
        "{args:?}: {run:?}"
    );
    for command in plugin.received().split_off(before) {
        let harmless = command["type"] == "bridge_status" || command["operation"] == "app_identity";
        assert!(harmless, "{args:?} sent {command}");
    }
}

#[test]
fn choices_and_lists_may_have_any_case_blanks_and_spare_commas() {
    let plugin = FakePlugin::start(|command| {
        let built_in = ["app_identity", "bridge_status"];
        let name = command["operation"].as_str().or(command["type"].as_str())?;
        (!built_in.contains(&name)).then(|| json!({"status": "completed"}).into())
    });
    for (args, request, field, value) in [
        (
            &["logs", "-l", "error,"][..],
            "console_logs",
            "/level",
            json!("error"),
        ),
        (
            &["logs", "-l", "error, Warn", "-l", "info"],
            "console_logs",
            "/level",
            json!("error,warn,info"),
        ),
        (
            &["runtime", "-k", "network,, Navigation"],
            "runtime_get_captured",
            "/kind",
            json!("network,navigation"),
        ),
        (
            &["runtime", "-l", " ERROR "],
            "runtime_get_captured",
            "/level",
            json!("error"),
        ),
        // The app knows these names, so their case is left alone.
        (
            &["ipc", "capture", "start", "--commands", "greet, saveAll,"],
            "ipc_capture",
            "/args/options/commands",
            json!(["greet", "saveAll"]),
        ),
        (
            &["workflow", "get", "run-1", "--include", "steps, evidence,"],
            "workflow_get",
            "/args/include",
            json!(["steps", "evidence"]),
        ),
        (
            &["wait", "--load-state", "Load"],
            "wait_for",
            "/load_state",
            json!("load"),
        ),
        // The names that `document.readyState` has for them.
        (
            &["wait", "--load-state", "complete"],
            "wait_for",
            "/load_state",
            json!("complete"),
        ),
        (
            &["wait", "--load-state", "interactive"],
            "wait_for",
            "/load_state",
            json!("interactive"),
        ),
        (
            &["wait", "#a", "--state", "Visible"],
            "wait_for",
            "/state",
            json!("visible"),
        ),
    ] {
        let command = sent(&plugin, args, request);
        assert_eq!(command.pointer(field), Some(&value), "{args:?}: {command}");
    }
}

#[test]
fn a_window_is_brought_to_the_front_before_its_page_is_used() {
    let [plugin, _] = plugins(&["window_focus", "execute_js", "wait_for"]);
    for (args, request) in [
        (&["eval", "1"][..], "execute_js"),
        (&["wait", "#a"], "wait_for"),
    ] {
        let before = plugin.received().len();
        let run = plugin.cli(&[args, &["--bring-to-front"]].concat());
        assert_eq!(run.code, 0, "{args:?}: {run:?}");
        let mut commands = plugin.received().split_off(before);
        commands.retain(|command| command["operation"] != "app_identity");
        let names: Vec<&Value> = commands.iter().map(|command| &command["type"]).collect();
        assert_eq!(names, ["window_focus", request], "{args:?}");
    }
}

#[test]
fn eval_waits_for_its_turn_and_not_only_for_its_script() {
    let plugin = FakePlugin::start(|command| {
        (command["type"] == "execute_js").then(|| {
            // Longer than the script may take plus the time for the answer.
            std::thread::sleep(Duration::from_secs(6));
            json!(2).into()
        })
    });
    let run = plugin.cli(&["eval", "--timeout", "1", "1+1"]);
    assert_eq!((run.code, run.stdout.trim()), (0, "2"), "{run:?}");
    assert_eq!(plugin.received_of("execute_js")[0]["timeout_ms"], 1);
}

#[test]
fn ipc_exec_runs_as_the_named_window_for_the_given_time() {
    let [current, older] = plugins(&["ipc_execute_command"]);
    let plain = ["ipc", "exec", "greet", "--args", r#"{"name":"x"}"#];
    for plugin in [&current, &older] {
        let expected = json!({
            "type": "ipc_execute_command",
            "command": "greet",
            "args": {"name": "x"},
            "window_id": "main",
        });
        assert_eq!(sent(plugin, &plain, "ipc_execute_command"), expected);
    }

    let flags = ["--window-id", "settings", "--timeout", "60000"];
    let command = sent(
        &current,
        &[&plain[..], &flags].concat(),
        "ipc_execute_command",
    );
    assert_eq!(command["window_id"], "settings");
    assert_eq!(command["timeout_ms"], 60_000);

    // It would run the command in `main`, or for 15 seconds.
    assert_too_old(&older, &[&plain[..], &flags[..2]].concat());
    assert_too_old(&older, &[&plain[..], &flags[2..]].concat());

    let run = current.cli(&["ipc", "exec", "greet", "--args", "{name}"]);
    assert_eq!(run.code, 1, "{run:?}");
    assert_eq!(current.received_of("ipc_execute_command").len(), 2);
}

#[test]
fn whatever_an_ipc_command_returns_is_a_result() {
    let result = json!({"error": "none", "base64": PNG.1});
    let answer = result.clone();
    let plugin = FakePlugin::start(move |command| {
        (command["type"] == "ipc_execute_command").then(|| answer.clone().into())
    });
    let run = plugin.cli(&["ipc", "exec", "report"]);
    assert_eq!(run.code, 0, "{run:?}");
    assert_eq!(run.json(), result);

    let action = json!([{"tool": "ipc_execute_command", "args": {"command": "report"}}]);
    let run = plugin.cli(&["batch", &action.to_string()]);
    assert_eq!(run.code, 0, "{run:?}");
    assert_eq!(run.json()["logs"][0]["result"], result);
}

/// The commands that read a log, with the request they make and the name of
/// the log.
const LOGS: [(&[&str], &str, &str); 4] = [
    (&["logs"], "console_logs", "console"),
    (&["ipc", "captured"], "ipc_get_captured", "ipc"),
    (&["events", "captured"], "event_get_captured", "events"),
    (&["runtime"], "runtime_get_captured", "runtime"),
];

#[test]
fn every_log_can_be_read_from_a_mark_on() {
    let [current, older] = plugins(&[
        "console_logs",
        "ipc_get_captured",
        "event_get_captured",
        "runtime_get_captured",
    ]);
    for (args, name, log) in LOGS {
        let args = [args, &["--since-mark", "mark_1"]].concat();
        assert_eq!(sent(&current, &args, name)["since_mark"], "mark_1");
        if log == "runtime" {
            assert_eq!(sent(&older, &args, name)["since_mark"], "mark_1");
        } else {
            assert_too_old(&older, &args);
        }
    }
}

#[test]
fn every_log_of_the_previous_run_can_be_read() {
    let current = FakePlugin::start(|command| {
        (command["type"] == "read_log_file").then(|| {
            let entry = json!({"timestamp": 1, "level": "error", "message": "last words"});
            json!({"count": 1, "entries": [entry], "previous": true}).into()
        })
    });
    let older = FakePlugin::start(older_plugin);
    for (args, _, log) in LOGS {
        let args = [args, &["--previous"]].concat();
        let command = sent(&current, &args, "read_log_file");
        assert_eq!(
            (&command["source"], &command["previous"]),
            (&json!(log), &json!(true))
        );
        let run = current.cli(&args);
        assert!(run.stdout.contains("last words"), "{run:?}");
        // The same reader works with and without the flag.
        match log {
            "console" => assert!(run.stdout.contains(" ERROR last words"), "{run:?}"),
            "ipc" => assert_eq!(run.json()["events"].as_array().unwrap().len(), 1),
            _ => assert_eq!(run.json()["entries"].as_array().unwrap().len(), 1),
        }
        assert_too_old(&older, &args);
    }

    // Log files take no plain text and no kind, only a pattern for the line.
    let filtered = ["logs", "--previous", "-n", "5", "-l", "warn,error", "-f"];
    let command = sent(
        &current,
        &[&filtered[..], &["a.b"]].concat(),
        "read_log_file",
    );
    let expected = json!({
        "type": "read_log_file",
        "source": "console",
        "lines": 5,
        "previous": true,
        "level": "warn,error",
        "pattern": r"(?i)a\.b",
        "window_id": "main",
    });
    assert_eq!(command, expected);
    let kinds = ["runtime", "--previous", "--kind", "network,navigation"];
    let command = sent(&current, &kinds, "read_log_file");
    assert_eq!(command["pattern"], r#""kind":"(?:network|navigation)""#);
    let run = current.cli(&[&kinds[..], &["--pattern", "404"]].concat());
    assert_eq!(run.code, 1, "{run:?}");
}

#[test]
fn a_call_of_the_previous_run_is_listed_once_with_how_it_went() {
    let line = |id: Value, command: &str, timestamp: u64, status: &str| json!({"id": id, "command": command, "timestamp": timestamp, "status": status});
    let log = [
        json!({"command": "by_an_older_plugin", "timestamp": 1}),
        json!({"command": "by_an_older_plugin", "timestamp": 1}),
        line(json!("page:1"), "load", 2, "started"),
        line(json!("page:2"), "save", 3, "started"),
        line(json!("page:2"), "save", 3, "failed"),
        line(json!("page:3"), "sync", 4, "started"),
        line(json!("page:1"), "load", 2, "succeeded"),
    ];
    let plugin = FakePlugin::start(move |command| {
        if command["type"] != "read_log_file" {
            return None;
        }
        let fits = |line: &&Value| match command["pattern"].as_str() {
            None => true,
            Some("(?i)started") => line["status"] == "started",
            Some(ids) => line["id"]
                .as_str()
                .is_some_and(|id| ids.contains(&id.replace(':', "\\:"))),
        };
        let mut lines: Vec<&Value> = log.iter().filter(fits).collect();
        let older = lines
            .len()
            .saturating_sub(command["lines"].as_u64()? as usize);
        lines.drain(..older);
        let count = lines.len();
        Some(json!({"count": count, "entries": lines, "truncated": older > 0}).into())
    });
    let old = ["by_an_older_plugin", "null"];
    let (load, save) = (["load", "\"succeeded\""], ["save", "\"failed\""]);
    let sync = ["sync", "\"started\""];
    for (flags, calls, truncated) in [
        (&[][..], &[old, old, load, save, sync][..], false),
        // `load` ended last.
        (&["--limit", "2"], &[load, sync], true),
        (&["--limit", "4"], &[old, load, save, sync], true),
        // Every call has such a line. Only `sync` did not return.
        (&["--filter", "started"], &[sync], false),
    ] {
        let run = plugin.cli(&[&["ipc", "captured", "--previous"], flags].concat());
        let result = run.json();
        let events = result["events"].as_array().unwrap();
        let listed: Vec<[String; 2]> = events
            .iter()
            .map(|call| {
                let command = call["command"].as_str().unwrap();
                [command.to_owned(), call["status"].to_string()]
            })
            .collect();
        assert_eq!(listed, calls, "{flags:?}: {run:?}");
        assert_eq!(result["count"], calls.len(), "{flags:?}");
        assert_eq!(result["truncated"], truncated, "{flags:?}");
    }
}

#[test]
fn an_empty_log_is_explained() {
    let plugin = FakePlugin::start(|command| {
        let answer = match command["type"].as_str()? {
            "read_log_file" => json!({"count": 0, "entries": [], "note": "No finished run"}),
            "console_logs" => json!({"count": 0, "logs": [], "olderDropped": true}),
            _ => return None,
        };
        Some(answer.into())
    });
    for (args, says) in [
        (&["logs", "--previous"][..], "No finished run"),
        (&["logs"], "Older entries may be missing"),
    ] {
        let run = plugin.cli(args);
        assert_eq!((run.code, &*run.stdout), (0, ""), "{args:?}: {run:?}");
        assert!(run.stderr.contains(says), "{args:?}: {run:?}");
    }
}

#[test]
fn a_mark_that_an_older_app_ignores_is_reported() {
    let plugin = FakePlugin::start(|command| {
        let since = |time: u64| [json!({"timestamp": time}), json!({"timestamp": 3000})];
        match command["type"].as_str()? {
            "runtime_get_captured" => Some(json!({"entries": since(1000)}).into()),
            "debug_snapshot" => {
                let logs = json!({"logs": since(500)});
                let (ipc, runtime) = (json!({"events": since(1000)}), json!({"entries": []}));
                Some(json!({"logs": logs, "ipc": ipc, "runtime": runtime}).into())
            }
            _ => older_plugin(command),
        }
    });
    let debug = ["debug", "snapshot", "--logs", "--ipc", "--runtime"];
    for (args, mark, ignored) in [
        (&["runtime"][..], "mark_2000_save", "runtime"),
        (&["runtime"], "a-typo", "runtime"),
        (&["runtime"], "mark_1000_save", ""),
        (&debug, "mark_2000_save", "logs, ipc"),
        (&debug, "a-typo", "logs, ipc"),
        (&debug, "mark_1000_save", "logs"),
        (&debug, "mark_500_save", ""),
    ] {
        let run = plugin.cli(&[args, &["--since-mark", mark]].concat());
        assert_eq!(run.code, 0, "{args:?} {mark}: {run:?}");
        let (warning, rest) = run.stderr.split_once(", so older").unwrap_or_default();
        let expected = match ignored {
            "" => String::new(),
            names => format!("warning: the app did not apply {mark} to {names}"),
        };
        assert_eq!(warning, expected, "{args:?} {mark}: {run:?}");
        assert!(rest.lines().count() <= 1, "{args:?} {mark}: {run:?}");
    }
}

#[test]
fn events_are_recorded_for_the_whole_app_unless_a_window_is_named() {
    let [current, older] = plugins(&["ipc_listen"]);
    let listen = &["events", "listen", "saved, app://ready,"][..];
    let stop = &["events", "stop"][..];
    let start = json!({
        "type": "ipc_listen",
        "action": "start",
        "events": ["saved", "app://ready"],
    });
    let end = json!({"type": "ipc_listen", "action": "stop"});
    for (args, expected) in [(listen, start), (stop, end)] {
        for plugin in [&current, &older] {
            assert_eq!(sent(plugin, args, "ipc_listen"), expected);
        }
        // `main` is a window like any other here.
        for window in ["settings", "main"] {
            let args = [args, &["--window-id", window]].concat();
            let mut expected = expected.clone();
            expected["window_id"] = json!(window);
            assert_eq!(sent(&current, &args, "ipc_listen"), expected);
            assert_too_old(&older, &args);
        }
    }
}

#[test]
fn act_press_keeps_the_target_beside_the_key() {
    let [plugin, _] = plugins(&["webview_act_and_verify"]);
    for (args, selector, key) in [
        (&["press", "@e5", "--key", "Enter"][..], "@e5", "Enter"),
        (&["press", "Enter"], "", "Enter"),
        (&["press", "--key", "Enter"], "", "Enter"),
        (&["click", "@e5"], "@e5", ""),
    ] {
        let command = sent(
            &plugin,
            &[&["act"], args].concat(),
            "webview_act_and_verify",
        );
        let given = |field: &str| command[field].as_str().unwrap_or_default();
        assert_eq!(
            (given("selector"), given("key")),
            (selector, key),
            "{args:?}"
        );
    }
}

/// A ref as a plugin sends it, for the element with this identity.
fn ref_to(element: &str) -> Value {
    json!({"tag": "button", "name": "Save", "selector": "button", "identity": element})
}

/// A plugin that gave the CLI `@e5` for `element-1` and `@e6` for `element-2`.
/// The page finds a stored element and marks it, unless `answer` knows better.
fn plugin_with_refs(
    is_older: bool,
    answer: impl Fn(&Value) -> Option<Reply> + Send + Sync + 'static,
) -> FakePlugin {
    let usual = move |command: &Value| match command["type"].as_str()? {
        "dom_snapshot" => {
            let refs = json!({"e5": ref_to("element-1"), "e6": ref_to("element-2")});
            Some(json!({"snapshot": "- button [ref=e5]", "refs": refs, "meta": {}}).into())
        }
        "execute_js" => {
            let script = command["script"].as_str()?;
            let (_, call) = script.split_once("resolveRef(\"")?;
            Some(match call.split_once('"')?.0 {
                "" => json!({"code": "stale_ref", "error": "no such element"}).into(),
                identity => json!(format!("[mark={identity}]")).into(),
            })
        }
        _ => older_plugin(command).filter(|_| is_older),
    };
    let plugin = FakePlugin::start(move |command| answer(command).or_else(|| usual(command)));
    let run = plugin.cli(&["snapshot", "-i"]);
    assert_eq!(run.code, 0, "{run:?}");
    plugin
}

/// From now on the CLI cannot store refs.
fn lock_out(plugin: &FakePlugin) {
    let lock = plugin.dir().join(".cache/tauri-connector/refs/refs.lock");
    std::fs::remove_file(&lock).unwrap();
    std::fs::create_dir(&lock).unwrap();
}

const ACT: &str = "webview_act_and_verify";

/// Plugins up to 0.17.12 give the same numbers to other elements with every
/// snapshot, also with one that another program takes.
#[test]
fn act_reaches_the_element_that_was_stored_for_a_ref() {
    let done = |command: &Value| {
        let now = json!({"e5": ref_to("element-3"), "e6": ref_to("element-2")});
        match command["type"].as_str()? {
            ACT => Some(json!({"verdict": "passed"}).into()),
            "get_cached_dom" => Some(json!({"refs": now}).into()),
            _ => None,
        }
    };
    let older = plugin_with_refs(true, done);
    let current = plugin_with_refs(false, done);
    let drag = ["act", "drag", "@e5", "--target-selector", "@e6"];
    let fields = ["selector", "target_selector", "wait_for_selector"];
    for (args, by_number, by_element) in [
        (
            &["act", "click", "@e5"][..],
            ["@e5", "", ""],
            ["[mark=element-1]", "", ""],
        ),
        (
            &drag,
            ["@e5", "@e6", ""],
            ["[mark=element-1]", "[mark=element-2]", ""],
        ),
        // The number still means the stored element.
        (
            &["act", "click", "#a", "--wait-selector", "@e6"],
            ["#a", "", "@e6"],
            ["#a", "", "@e6"],
        ),
    ] {
        for (plugin, expected) in [(&current, by_number), (&older, by_element)] {
            let command = sent(plugin, args, ACT);
            let given = fields.map(|field| command[field].as_str().unwrap_or_default());
            assert_eq!(given, expected, "{args:?}");
        }
    }
    assert!(current.received_of("get_cached_dom").is_empty());

    let before = older.received_of(ACT).len();
    for (args, says) in [
        (&["act", "click", "@e9"][..], "no stored ref @e9"),
        (
            &["act", "click", "#a", "--wait-selector", "@e5"],
            "stale_ref",
        ),
    ] {
        let run = older.cli(args);
        assert_eq!((run.code, &*run.stdout), (1, ""), "{args:?}: {run:?}");
        assert!(run.stderr.contains(says), "{args:?}: {run:?}");
    }
    assert_eq!(older.received_of(ACT).len(), before);
}

#[test]
fn act_finds_the_stored_element_when_the_app_has_lost_a_ref() {
    let plugin = plugin_with_refs(false, |command| {
        let lost = command["selector"] == "@e5";
        (command["type"] == ACT).then(|| match lost {
            true => Reply::not_dispatched("ref_not_cached", "no such ref"),
            false => json!({"verdict": "passed"}).into(),
        })
    });
    let run = plugin.cli(&["act", "click", "@e5"]);
    assert_eq!(run.code, 0, "{run:?}");
    let sent = plugin.received_of(ACT);
    let sent: Vec<&Value> = sent.iter().map(|command| &command["selector"]).collect();
    assert_eq!(sent, ["@e5", "[mark=element-1]"]);
}

#[test]
fn the_numbers_that_an_older_plugin_assigns_anew_are_stored() {
    let shown = json!({"e5": ref_to("element-3")});
    // The row of @e6 is only in a file: nobody has seen that it is another one.
    let all = json!({"e5": ref_to("element-3"), "e6": ref_to("element-4")});
    let numbered = json!({"snapshot": "- link [ref=e5]", "refs": shown, "allRefs": all});
    let report = move |command: &Value| {
        let evidence = json!({"snapshot": {"dom": numbered}});
        match command["type"].as_str()? {
            "debug_snapshot" => Some(evidence["snapshot"].clone().into()),
            ACT if command["selector"] == "#gone" => {
                let mut reply = Reply::failed("target_not_found", "no such element");
                if let Reply::Outcome(outcome) = &mut reply {
                    outcome.data = evidence;
                }
                Some(reply)
            }
            ACT => Some(evidence.into()),
            _ => None,
        }
    };
    for (args, code) in [
        (&["act", "click", "#add", "--dom"][..], 0),
        (&["act", "click", "#gone", "--dom"], 1),
        (&["debug", "snapshot", "--dom"], 0),
    ] {
        let plugin = plugin_with_refs(true, report.clone());
        let run = plugin.cli(args);
        assert_eq!(run.code, code, "{args:?}: {run:?}");
        let printed = format!("{}{}", run.stdout, run.stderr);
        assert!(printed.contains("[ref=e5]"), "{args:?}: {run:?}");
        assert!(!printed.contains("element-"), "{args:?}: {run:?}");

        let run = plugin.cli(&["get", "text", "@e5"]);
        assert!(run.stdout.contains("element-3"), "{args:?}: {run:?}");
        let run = plugin.cli(&["get", "text", "@e6"]);
        assert_eq!((run.code, &*run.stdout), (1, ""), "{args:?}: {run:?}");

        // Whoever gets numbers that could not be stored has to know.
        lock_out(&plugin);
        let run = plugin.cli(args);
        let printed = format!("{}{}", run.stdout, run.stderr);
        assert_eq!(run.code, 1, "{args:?}: {run:?}");
        assert!(printed.contains("[ref=e5]"), "{args:?}: {run:?}");
        assert!(run.stderr.contains("ref cache"), "{args:?}: {run:?}");
    }

    // Neither a current plugin, which sends no table, nor a page without
    // elements to number takes a number away.
    for (is_older, dom) in [
        (false, json!({"snapshot": "-"})),
        (true, json!({"snapshot": "-", "refs": {}})),
    ] {
        let plugin = plugin_with_refs(is_older, move |command| {
            (command["type"] == ACT).then(|| json!({"snapshot": {"dom": dom}}).into())
        });
        let run = plugin.cli(&["act", "click", "#add", "--dom"]);
        assert_eq!(run.code, 0, "{run:?}");
        let run = plugin.cli(&["get", "text", "@e5"]);
        assert_eq!(run.stdout.trim(), "[mark=element-1]", "{run:?}");
    }
}

#[test]
fn a_ref_in_a_batch_means_the_element_it_was_shown_for() {
    const COMMANDS: [&str; 7] = [
        "interact",
        "keyboard",
        "get_styles",
        "screenshot",
        "wait_for",
        "find_element",
        ACT,
    ];
    let answer = |command: &Value| {
        let now = json!({"e5": ref_to("element-3"), "e6": ref_to("element-2")});
        match command["type"].as_str()? {
            "get_cached_dom" => Some(json!({"refs": now}).into()),
            name => (COMMANDS.contains(&name)).then(|| json!({"count": 1}).into()),
        }
    };
    let older = plugin_with_refs(true, answer);
    let current = plugin_with_refs(false, answer);
    let batch = |plugin: &FakePlugin, tool: &str, args: &Value| {
        let before = plugin.received().len();
        let spec = json!([{"tool": tool, "args": args}]);
        let run = plugin.cli(&["batch", &spec.to_string()]);
        let mut sent = plugin.received().split_off(before);
        sent.retain(|command| COMMANDS.iter().any(|name| command["type"] == *name));
        (run, sent)
    };

    let (one, two) = ("[mark=element-1]", "[mark=element-2]");
    let click = json!({"action": "click"});
    let drag = json!({"action": "drag", "selector": "#a"});
    let press = json!({"action": "press", "key": "a"});
    let text = json!({"strategy": "text"});
    let side = json!({"action": "click", "windowId": "side"});
    for (tool, args, name, given, meant) in [
        ("webview_interact", &click, "selector", "@e5", one),
        ("webview_interact", &drag, "targetSelector", "@e6", two),
        ("webview_interact", &drag, "target_selector", "@e6", two),
        ("webview_keyboard", &press, "selector", "ref=e5", one),
        ("webview_get_styles", &json!({}), "selector", "e5", one),
        ("webview_screenshot", &json!({}), "selector", "@e5", one),
        (ACT, &click, "selector", "@e5", one),
        // The app looks these up again and again, and means the same by them.
        (ACT, &drag, "waitForSelector", "@e6", "@e6"),
        (ACT, &drag, "wait_for_selector", "@e6", "@e6"),
        ("webview_wait_for", &json!({}), "selector", "@e6", "@e6"),
        // A text and a selector.
        ("webview_find_element", &text, "selector", "e5", "e5"),
        ("webview_interact", &side, "selector", "#a", "#a"),
    ] {
        let mut args = args.clone();
        args[name] = json!(given);
        let field = match name {
            "targetSelector" => "target_selector",
            "waitForSelector" => "wait_for_selector",
            _ => name,
        };
        // A current plugin never gives a number to another element.
        for (plugin, expected) in [(&older, meant), (&current, given)] {
            let (run, sent) = batch(plugin, tool, &args);
            assert_eq!(run.code, 0, "{tool} {args}: {run:?}");
            let sent: Vec<&Value> = sent.iter().map(|command| &command[field]).collect();
            assert_eq!(sent, [expected], "{tool} {args}");
        }
    }

    let elsewhere = json!({"action": "click", "selector": "@e5", "windowId": "side"});
    for (tool, args, says) in [
        (
            "webview_interact",
            &json!({"action": "click", "selector": "@e9"}),
            "no stored ref @e9",
        ),
        ("webview_wait_for", &json!({"selector": "@e5"}), "stale_ref"),
        (
            ACT,
            &json!({"action": "click", "selector": "#a", "waitForSelector": "@e5"}),
            "stale_ref",
        ),
        ("webview_interact", &elsewhere, "without --window-id side"),
    ] {
        let (run, sent) = batch(&older, tool, args);
        assert_eq!(run.code, 1, "{tool} {args}: {run:?}");
        let log = &run.json()["logs"][0];
        assert_eq!(log["outcome"]["execution"], "not_dispatched", "{log}");
        assert!(log["error"].as_str().unwrap().contains(says), "{log}");
        assert!(sent.is_empty(), "{tool} {args}: {sent:?}");
    }
    let (run, sent) = batch(&current, "webview_interact", &elsewhere);
    assert_eq!((run.code, &sent[0]["selector"]), (0, &json!("@e5")));
}

#[test]
fn act_refuses_what_an_older_plugin_does_not_know() {
    let [current, older] = plugins(&[ACT]);
    for action in ["check", "uncheck", "scroll-into-view"] {
        let args = ["act", action, "#switch"];
        assert_eq!(sent(&current, &args, ACT)["action"], action);
        assert_too_old(&older, &args);
    }
}

#[test]
fn the_numbers_in_the_report_of_a_batch_are_stored() {
    // A scoped snapshot gives @e5 to the element that its selector names.
    let answer = |command: &Value| {
        let dom = |element: &str| {
            let refs = json!({"e5": ref_to(element)});
            json!({"snapshot": "- link [ref=e5]", "refs": refs, "meta": {}})
        };
        let new = dom("element-3");
        match command["type"].as_str()? {
            "dom_snapshot" => {
                std::thread::sleep(Duration::from_millis(20));
                Some(dom(command["selector"].as_str()?.strip_prefix('#')?).into())
            }
            "get_cached_dom" | "find_element" => Some(new.into()),
            "debug_snapshot" => Some(json!({"dom": new}).into()),
            ACT if command["selector"] == "#gone" => {
                let mut reply = Reply::failed("target_not_found", "no such element");
                if let Reply::Outcome(outcome) = &mut reply {
                    outcome.data = json!({"snapshot": {"dom": new}});
                }
                Some(reply)
            }
            ACT => Some(json!({"snapshot": {"dom": new}}).into()),
            _ => None,
        }
    };
    let snapshot = |id: &str, element: &str, after: &[&str]| {
        let args = json!({"selector": format!("#{element}")});
        json!({"id": id, "tool": "webview_dom_snapshot", "args": args, "dependsOn": after})
    };
    let late = snapshot("late", "element-4", &["early"]);
    let early = snapshot("early", "element-3", &[]);
    let mut unseen = early.clone();
    unseen["omitResult"] = json!(true);
    let mut elsewhere = early.clone();
    elsewhere["args"]["windowId"] = json!("side");
    let only = |tool: &str, args: Value| json!([{"tool": tool, "args": args}]);
    let act = |selector: &str| only(ACT, json!({"action": "click", "selector": selector}));
    let find = only("webview_find_element", json!({"selector": "a"}));
    let ordered = json!({"mode": "parallel", "actions": [late, early]});
    for (spec, code, main, side) in [
        (json!([early]), 0, "element-3", ""),
        (only("get_cached_dom", json!({})), 0, "element-3", ""),
        (only("debug_snapshot", json!({})), 0, "element-3", ""),
        (find, 0, "element-3", ""),
        (act("#add"), 0, "element-3", ""),
        (act("#gone"), 1, "element-3", ""),
        // What ran last counts, not what is listed last.
        (ordered, 0, "element-4", ""),
        // Nobody has seen these numbers.
        (json!([unseen]), 0, "element-1", ""),
        // Every window has its own.
        (json!([elsewhere]), 0, "element-1", "element-3"),
    ] {
        let plugin = plugin_with_refs(true, answer);
        let run = plugin.cli(&["batch", &spec.to_string()]);
        assert_eq!(run.code, code, "{spec}: {run:?}");
        for (window, element) in [("main", main), ("side", side)] {
            let run = plugin.cli(&["--window-id", window, "get", "text", "@e5"]);
            let expected = match element {
                "" => String::new(),
                _ => format!("[mark={element}]"),
            };
            assert_eq!(run.stdout.trim(), expected, "{spec}, {window}: {run:?}");
        }

        lock_out(&plugin);
        let run = plugin.cli(&["batch", &spec.to_string()]);
        let shown = run.stdout.contains("[ref=e5]");
        assert_eq!(run.stderr.contains("ref cache"), shown, "{spec}: {run:?}");
        assert_eq!(run.code, i32::from(shown), "{spec}: {run:?}");
    }
}

/// Plugins up to 0.17.12 number the whole page anew with every snapshot, and
/// rows that are only in a file may have a number that is known from before.
#[test]
fn a_snapshot_in_a_batch_replaces_the_refs_of_an_older_plugin() {
    for (tool, is_older, known, in_file) in [
        ("webview_dom_snapshot", true, "", ""),
        ("debug_snapshot", true, "", ""),
        (ACT, true, "", ""),
        // This shows a snapshot again, and its whole table with it.
        ("get_cached_dom", true, "element-2", "element-4"),
        ("webview_dom_snapshot", false, "element-2", "element-4"),
        ("debug_snapshot", false, "element-2", "element-4"),
        (ACT, false, "element-2", "element-4"),
    ] {
        let shown = json!({"e5": ref_to("element-3")});
        let all = json!({"e5": ref_to("element-3"), "e7": ref_to("element-4")});
        let folded = if is_older { Value::Null } else { json!(0) };
        let mut dom = json!({"snapshot": "- link [ref=e5]", "meta": {"collapsedCount": folded}});
        if tool == "get_cached_dom" {
            dom["refs"] = all;
        } else {
            (dom["refs"], dom["allRefs"]) = (shown, all);
        }
        let plugin = plugin_with_refs(is_older, move |command| {
            Some(match command["type"].as_str()? {
                "dom_snapshot" if command["selector"].is_null() => return None,
                "dom_snapshot" | "get_cached_dom" => dom.clone().into(),
                "debug_snapshot" => json!({"dom": dom}).into(),
                ACT => json!({"snapshot": {"dom": dom}}).into(),
                _ => return None,
            })
        });
        let args = match tool {
            "webview_dom_snapshot" => json!({"selector": "#part"}),
            ACT => json!({"action": "click", "selector": "#add"}),
            _ => json!({}),
        };
        let spec = json!([{"tool": tool, "args": args}]);
        let run = plugin.cli(&["batch", &spec.to_string()]);
        assert_eq!(run.code, 0, "{tool}: {run:?}");
        for (target, element) in [("@e5", "element-3"), ("@e6", known), ("@e7", in_file)] {
            let run = plugin.cli(&["get", "text", target]);
            let expected = match element {
                "" => (1, String::new()),
                _ => (0, format!("[mark={element}]")),
            };
            let found = (run.code, run.stdout.trim().to_string());
            assert_eq!(found, expected, "{tool}, {is_older}, {target}: {run:?}");
        }
    }
}

/// Such a plugin numbers all rows, also those that are not in its text. Whoever
/// reads them elsewhere must not reach what a number meant before.
#[test]
fn numbers_that_only_other_rows_show_void_the_refs_of_an_older_plugin() {
    let batch = |tool: &str, args: Value| json!([{"tool": tool, "args": args}]).to_string();
    let part = batch("webview_dom_snapshot", json!({"selector": "#part"}));
    let debug = batch("debug_snapshot", json!({}));
    let act = batch(ACT, json!({"action": "click", "selector": "#add"}));
    let commands = [
        &["act", "click", "#add", "--dom"][..],
        &["debug", "snapshot", "--dom"],
        &["batch", &part],
        &["batch", &debug],
        &["batch", &act],
    ];
    let structure = batch("webview_dom_snapshot", json!({"mode": "structure"}));
    let accessibility = batch("webview_dom_snapshot", json!({"type": "accessibility"}));
    let other_modes = [&["batch", &*structure][..], &["batch", &accessibility]];

    // Nobody has to read the file for this, and here it does not exist.
    let in_files = json!({"allRefsPath": "/logs/abc/refs.json"});
    // The files could not be written: the report has their rows.
    let in_report = json!({"splitFailed": true});
    for (commands, meta, void) in [
        (&commands[..], &in_files, true),
        (&commands, &in_report, true),
        // No row has a ref.
        (&commands, &json!({}), false),
        // They give no numbers.
        (&other_modes, &in_files, false),
    ] {
        for args in commands {
            let dom = json!({"snapshot": "- text", "refs": {}, "meta": meta});
            let plugin = plugin_with_refs(true, move |command| {
                let is_first = command["mode"] == "ai" && command["selector"].is_null();
                Some(match command["type"].as_str()? {
                    "dom_snapshot" if !is_first => dom.clone().into(),
                    "debug_snapshot" => json!({"dom": dom}).into(),
                    ACT => json!({"snapshot": {"dom": dom}}).into(),
                    _ => return None,
                })
            });
            let run = plugin.cli(args);
            assert_eq!(run.code, 0, "{args:?}: {run:?}");
            let says_so = run.stderr.contains("Do not use earlier refs");
            assert_eq!(says_so, void, "{args:?}, {meta}: {run:?}");
            assert!(!run.stderr.contains("warning"), "{args:?}: {run:?}");

            let run = plugin.cli(&["get", "text", "@e5"]);
            let expected = if void {
                (1, "")
            } else {
                (0, "[mark=element-1]\n")
            };
            let found = (run.code, &*run.stdout);
            assert_eq!(found, expected, "{args:?}, {meta}: {run:?}");
        }
    }
}

/// Plugins up to 0.17.12 may count anew for a search, and they do not say which
/// elements the numbers in its result mean.
#[test]
fn a_number_that_a_search_gives_to_an_unknown_element_finds_nothing() {
    let row = |id: &str| format!("- button \"Save\" [ref={id}]");
    for (is_older, omitted, beside, working) in [
        (true, false, "e5", &["e6"][..]),
        (true, false, "e6", &[]),
        // Nobody has seen the numbers.
        (true, true, "e6", &["e5", "e6"]),
        // A current plugin never gives a number to another element.
        (false, false, "e6", &["e5", "e6"]),
    ] {
        let found = json!({"line": 2, "content": row("e5"), "context": [row(beside)]});
        let mut report = json!({"matches": [found], "total": 1, "pattern": "Save"});
        if !is_older {
            report["truncated"] = json!(false);
        }
        let plugin = plugin_with_refs(is_older, move |command| {
            (command["type"] == "search_snapshot").then(|| report.clone().into())
        });
        let search = json!([{
            "tool": "webview_search_snapshot",
            "args": {"pattern": "Save"},
            "omitResult": omitted,
        }]);
        let run = plugin.cli(&["batch", &search.to_string()]);
        assert_eq!(run.code, 0, "{run:?}");
        assert_eq!(run.stdout.contains("[ref=e5]"), !omitted, "{run:?}");
        for (id, element) in [("e5", "element-1"), ("e6", "element-2")] {
            let run = plugin.cli(&["get", "text", &format!("@{id}")]);
            if working.contains(&id) {
                assert_eq!(run.stdout.trim(), format!("[mark={element}]"), "{run:?}");
            } else {
                assert_eq!((run.code, &*run.stdout), (1, ""), "{id}: {run:?}");
                assert!(run.stderr.contains("stale_ref"), "{id}: {run:?}");
            }
        }
    }
}

/// What a report says about an image, with the image itself.
fn evidence() -> Value {
    json!({"path": "shots/1.png", "bytes": 8, "mimeType": "image/png", "base64": PNG.1})
}

#[test]
fn an_image_is_named_and_never_printed() {
    let plugin = FakePlugin::start(|command| {
        let report = match command["type"].as_str()? {
            "debug_snapshot" => json!({"screenshot": evidence()}),
            "webview_act_and_verify" if command["action"] == "click" => {
                json!({"screenshot": evidence()})
            }
            // Where plugins up to 0.17.12 put it.
            "webview_act_and_verify" if command["action"] == "hover" => {
                json!({"snapshot": {"screenshot": evidence()}})
            }
            "webview_act_and_verify" => {
                let mut error = json!({"code": "condition_timeout", "message": "not saved"});
                error["phase"] = json!("verifying");
                return Some(Reply::Error(
                    json!({
                        "error": "not saved",
                        "outcome": {
                            "execution": "failed",
                            "effect": "possible",
                            "error": error,
                            "data": {"screenshot": evidence()},
                        },
                    })
                    .to_string(),
                ));
            }
            "artifact_read" => evidence(),
            _ => return None,
        };
        Some(report.into())
    });
    for (args, code) in [
        (&["debug", "snapshot", "--screenshot"][..], 0),
        (&["act", "click", "#save", "--screenshot"], 0),
        (&["act", "hover", "#save", "--screenshot"], 0),
        (&["act", "fill", "#name", "x", "--screenshot"], 1),
        (&["artifacts", "show", "shot_1"], 0),
    ] {
        let run = plugin.cli(args);
        assert_eq!(run.code, code, "{args:?}: {run:?}");
        let printed = format!("{}{}", run.stdout, run.stderr);
        assert!(printed.contains("shots/1.png"), "{args:?}: {run:?}");
        assert!(!printed.contains(PNG.1), "{args:?}: {run:?}");
    }

    let actions = json!([
        {"tool": "debug_snapshot", "args": {"includeScreenshot": true}},
        {"tool": "artifact_read", "args": {"artifact": "shot_1"}},
        {"tool": "webview_act_and_verify", "args": {"action": "click", "selector": "#save"}},
        {"tool": "webview_act_and_verify", "args": {"action": "press", "key": "Enter"}},
    ]);
    let run = plugin.cli(&["batch", &actions.to_string()]);
    assert_eq!(run.code, 1, "{run:?}");
    assert!(run.stdout.matches("shots/1.png").count() >= 4, "{run:?}");
    assert!(!run.stdout.contains(PNG.1), "{run:?}");
}

#[test]
fn a_capture_in_the_apps_memory_is_saved_on_request() {
    let plugin = FakePlugin::start(|command| {
        (command["operation"] == "artifact_read").then(|| {
            let mut report = json!({"artifactId": command["args"]["artifactId"]});
            if command["args"]["includeImage"] == true {
                report["base64"] = json!(PNG.1);
            }
            report.into()
        })
    });
    let id = format!("{INSTANCE}:artifact:1");
    let run = plugin.cli(&["artifacts", "show", &id]);
    assert_eq!(run.code, 0, "{run:?}");
    assert!(run.json()["path"].is_null(), "{run:?}");
    assert!(run.stderr.contains("--save"), "{run:?}");

    // `--base64` is what 0.17.12 called it.
    for flag in ["--save", "--base64"] {
        let run = plugin.cli(&["artifacts", "show", &id, flag]);
        assert_eq!(run.code, 0, "{run:?}");
        assert!(!run.stdout.contains(PNG.1), "{run:?}");
        let report = run.json();
        let path = Path::new(report["path"].as_str().unwrap());
        assert!(path.starts_with(plugin.app_dir()), "{report}");
        assert_eq!(std::fs::read(path).unwrap(), PNG.0);
        assert_eq!(report["bytes"], PNG.0.len());
    }
}

#[test]
fn a_comparison_that_did_not_pass_exits_one_and_prints_its_report() {
    let legacy = ["shot_1".to_string(), "shot_2".to_string()];
    let protected = [1, 2].map(|n| format!("{INSTANCE}:artifact:{n}"));
    for (ids, report, code) in [
        (&legacy, json!({"passed": true, "metric": "pixel-diff"}), 0),
        (&legacy, json!({"passed": false, "metric": "pixel-diff"}), 1),
        (&legacy, json!({"metric": "unknown"}), 1),
        (&protected, json!({"comparable": true, "equal": true}), 0),
        (&protected, json!({"comparable": true, "equal": false}), 1),
        (&protected, json!({"comparable": false, "equal": null}), 1),
    ] {
        let answer = report.clone();
        let plugin = FakePlugin::start(move |command| {
            let compare = [&command["type"], &command["operation"]];
            let compare = compare.iter().any(|name| **name == "artifact_compare");
            compare.then(|| answer.clone().into())
        });
        let run = plugin.cli(&["artifacts", "compare", &ids[0], &ids[1]]);
        assert_eq!(run.code, code, "{report}: {run:?}");
        assert_eq!(run.json(), report);
    }
}

#[test]
fn a_warning_in_a_report_is_also_on_stderr() {
    let warned = |code: &str| json!({"warnings": [{"code": code, "message": "look"}]});
    let plugin = FakePlugin::start(move |command| {
        let report = match command["type"].as_str()? {
            "window_focus" => {
                let mut report = warned("focus_not_acquired");
                report["focused"] = json!(false);
                report
            }
            "window_resize" => warned("size_not_applied"),
            "clear_logs" => warned("page_not_drained"),
            "execute_js" => json!(2),
            name => {
                let read = LOGS.iter().any(|(_, request, _)| *request == name);
                if !read && name != "read_log_file" {
                    return None;
                }
                let mut report = warned("entries_lost");
                report["entries"] = json!([]);
                report
            }
        };
        Some(report.into())
    });
    let mut commands = vec![
        (vec!["windows", "focus"], "focus_not_acquired"),
        (
            vec!["eval", "--bring-to-front", "1+1"],
            "focus_not_acquired",
        ),
        (vec!["resize", "800", "600"], "size_not_applied"),
        (vec!["clear", "logs"], "page_not_drained"),
    ];
    for (args, ..) in LOGS {
        commands.push((args.to_vec(), "entries_lost"));
        commands.push(([args, &["--previous"]].concat(), "entries_lost"));
    }
    for (args, code) in commands {
        let run = plugin.cli(&args);
        assert_eq!(run.code, 0, "{args:?}: {run:?}");
        assert_eq!(
            run.stderr.trim(),
            format!("warning: {code}: look"),
            "{args:?}"
        );
    }
}

#[test]
fn what_a_debug_report_lacks_is_also_on_stderr() {
    let failed = || json!({"error": "it is minimized", "outcome": {"execution": "failed"}});
    let plugin = FakePlugin::start(move |command| {
        let report = match command["type"].as_str()? {
            "debug_snapshot" => {
                let warning = json!({"code": "page_not_drained", "message": "look"});
                json!({"screenshot": failed(), "logs": {"logs": [], "warnings": [warning]}})
            }
            "webview_act_and_verify" if command["action"] == "click" => {
                json!({"screenshot": failed(), "snapshot": {"dom": failed()}})
            }
            // Where plugins up to 0.17.12 put it.
            "webview_act_and_verify" if command["action"] == "hover" => {
                json!({"snapshot": {"screenshot": failed()}})
            }
            "webview_act_and_verify" => {
                let mut reply = Reply::failed("target_not_found", "no such element");
                if let Reply::Outcome(outcome) = &mut reply {
                    outcome.data = json!({"screenshot": failed()});
                }
                return Some(reply);
            }
            _ => return None,
        };
        Some(report.into())
    });
    let picture = "warning: no screenshot: it is minimized";
    for (args, code, says) in [
        (
            &["debug", "snapshot", "--screenshot", "--logs"][..],
            0,
            &[picture, "warning: page_not_drained: look"][..],
        ),
        (
            &["act", "click", "#a", "--screenshot", "--dom"],
            0,
            &[picture, "warning: no dom: it is minimized"],
        ),
        (&["act", "hover", "#a", "--screenshot"], 0, &[picture]),
        (&["act", "focus", "#a", "--screenshot"], 1, &[picture]),
    ] {
        let run = plugin.cli(args);
        assert_eq!(run.code, code, "{args:?}: {run:?}");
        let mut lines: Vec<&str> = run.stderr.lines().collect();
        lines.retain(|line| line.starts_with("warning: "));
        assert_eq!(lines, says, "{args:?}: {run:?}");
    }
}

/// The page of an app whose snapshots and search results no pipe can hold.
fn long_page(command: &Value) -> Option<Reply> {
    let refs = |id: &str| json!({id: {"tag": "button", "name": "Save", "selector": "#save"}});
    let answer = match command["type"].as_str()? {
        "dom_snapshot" => {
            let text = "- button \"Save\" [ref=e5]\n".repeat(20_000);
            json!({"snapshot": text, "refs": refs("e5"), "meta": {}})
        }
        "find_element" => {
            let elements = vec![json!({"tag": "button", "ref": "@e6"}); 20_000];
            json!({"count": elements.len(), "elements": elements, "refs": refs("e6")})
        }
        "execute_js" => json!("Save"),
        _ => return None,
    };
    Some(answer.into())
}

const LONG: [(&[&str], &str); 2] = [
    (&["snapshot", "-i", "--no-split"], "@e5"),
    (&["find", "button"], "@e6"),
];

#[test]
fn a_command_finishes_its_work_when_nobody_reads_its_output() {
    let plugin = FakePlugin::start(long_page);
    let closed = || std::io::pipe().unwrap().1;
    for (args, id) in LONG {
        let mut command = plugin.command(args);
        let status = command.stdout(closed()).stderr(closed()).status().unwrap();
        assert_eq!(status.code(), Some(0), "{args:?}");
        let read = plugin.cli(&["get", "text", id]);
        assert_eq!(read.code, 0, "{args:?} did not store {id}: {read:?}");
    }
}

#[test]
fn refs_can_be_used_while_a_pager_still_shows_them() {
    let plugin = FakePlugin::start(long_page);
    for (args, id) in LONG {
        let mut command = plugin.command(args);
        let command = command.stdout(Stdio::piped()).stderr(Stdio::null());
        let mut shown = command.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while plugin.cli(&["get", "text", id]).code != 0 {
            assert!(Instant::now() < deadline, "{args:?} did not store {id}");
        }
        assert!(shown.try_wait().unwrap().is_none(), "{args:?} was not long");
        drop(shown.stdout.take());
        assert_eq!(shown.wait().unwrap().code(), Some(0), "{args:?}");
    }
}

#[test]
fn saved_snapshots_of_an_older_app_are_found_through_its_record() {
    let plugin = FakePlugin::start(older_plugin);
    let session = plugin.app_dir().join("snapshots").join("abc");
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(session.join("layout.txt"), "the page").unwrap();
    std::fs::write(session.join("meta.json"), r#"{"files":[]}"#).unwrap();

    let run = plugin.cli(&["snapshots", "list"]);
    assert_eq!((run.code, &*run.stdout), (1, ""), "{run:?}");

    plugin.write_record(INSTANCE);
    let run = plugin.cli(&["snapshots", "list"]);
    assert_eq!(run.code, 0, "{run:?}");
    assert!(run.stdout.starts_with("abc "), "{run:?}");
    let run = plugin.cli(&["snapshots", "read", "abc"]);
    assert_eq!((run.code, run.stdout.trim()), (0, "the page"), "{run:?}");

    // The record of another process of the app is no help.
    plugin.write_record("another-instance");
    let run = plugin.cli(&["snapshots", "list"]);
    assert_eq!((run.code, &*run.stdout), (1, ""), "{run:?}");
}

/// The app runs a spec that names no window in `main`.
#[test]
fn a_workflow_runs_in_the_selected_window_unless_its_spec_names_one() {
    let plugin = FakePlugin::start(|command| {
        (command["type"] == "workflow").then(|| json!({"status": "completed"}).into())
    });
    let steps = json!([{"id": "a", "windowId": "log"}, {"id": "b"}]);
    let open = json!({"runKey": "k", "steps": steps});
    let in_main = json!({"runKey": "k", "steps": steps, "windowId": "main"});
    let in_settings = json!({"runKey": "k", "steps": steps, "windowId": "settings"});
    let no_object = json!([open]);
    let settings = &["--window-id", "settings"][..];
    for (flags, spec, expected) in [
        (settings, &open, &in_settings),
        (settings, &in_main, &in_main),
        // The app says what is wrong with it.
        (settings, &no_object, &no_object),
        (&[], &open, &open),
        (&["--window-id", "main"], &open, &open),
    ] {
        let text = spec.to_string();
        let args = [flags, &["workflow", "run", &text]].concat();
        let command = sent(&plugin, &args, "workflow_run");
        assert_eq!(&command["args"]["spec"], expected, "{args:?}");
    }
}

#[test]
fn a_run_can_be_read_after_a_restart_but_not_changed() {
    let restarted = Arc::new(AtomicBool::new(false));
    let state = restarted.clone();
    let plugin = FakePlugin::start(move |command| {
        let restarted = state.load(Ordering::Relaxed);
        if command["type"] == "workflow" {
            let report = json!({
                "runId": "run-1",
                "status": "completed",
                "recoveredFromJournal": restarted,
            });
            return Some(report.into());
        }
        let identity = json!({
            "appInstanceId": "second-instance",
            "appId": "dev.example.fake",
            "pid": std::process::id(),
            "startedAt": 2,
            "inspectionProtocolVersion": 1,
        });
        (restarted && command["operation"] == "app_identity").then(|| identity.into())
    });
    let start = plugin.cli(&["workflow", "run", "{}"]);
    assert_eq!(start.code, 0, "{start:?}");
    let cancel = |run_id: &str, code: &str| {
        let before = plugin.received_of("workflow_cancel").len();
        let run = plugin.cli(&["workflow", "cancel", run_id]);
        assert_eq!((run.code, &*run.stdout), (1, ""), "{run:?}");
        assert!(run.stderr.contains(code), "{run:?}");
        assert_eq!(plugin.received_of("workflow_cancel").len(), before);
    };
    // The CLI remembers which process ran what, but not on Windows.
    if cfg!(unix) {
        let run = plugin.cli(&["workflow", "cancel", "run-1"]);
        assert_eq!(run.code, 0, "{run:?}");
    } else {
        cancel("run-1", "app_identity_required");
    }
    cancel("run-9", "app_identity_required");

    restarted.store(true, Ordering::Relaxed);
    for command in [
        plugin.bare_command(&["workflow", "get", "run-1"]),
        plugin.command(&["workflow", "get", "run-1"]),
    ] {
        let read = run(command);
        assert_eq!(read.code, 0, "{read:?}");
        assert_eq!(read.json()["runId"], "run-1");
        assert_eq!(read.stderr, "");
    }
    let code = if cfg!(unix) { "mismatch" } else { "required" };
    cancel("run-1", &format!("app_identity_{code}"));
}
