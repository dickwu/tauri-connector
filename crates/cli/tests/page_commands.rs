//! Page commands of the built CLI against a fake plugin: what they send, what
//! they print and how they exit.

mod support;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{json, Value};
use support::{FakePlugin, Reply, Run};

/// Every command that needs the page, with the `type` it sends.
const PAGE_COMMANDS: &[(&str, &[&str])] = &[
    ("interact", &["click", "#x"]),
    ("interact", &["dblclick", "#x"]),
    ("interact", &["hover", "#x"]),
    ("interact", &["focus", "#x"]),
    ("interact", &["check", "#x"]),
    ("interact", &["uncheck", "#x"]),
    ("interact", &["select", "#x", "a"]),
    ("interact", &["scroll"]),
    ("interact", &["scroll", "up", "50", "--selector", "#x"]),
    ("interact", &["scrollintoview", "#x"]),
    ("interact", &["drag", "#x", "#y"]),
    ("interact", &["drag", "#x", "10,20"]),
    ("keyboard", &["fill", "#x", "text"]),
    ("keyboard", &["type", "#x", "text"]),
    ("keyboard", &["press", "Enter"]),
    ("execute_js", &["get", "title"]),
    ("execute_js", &["get", "url"]),
    ("execute_js", &["get", "text", "#x"]),
    ("execute_js", &["get", "html", "#x"]),
    ("execute_js", &["get", "value", "#x"]),
    ("execute_js", &["get", "attr", "#x", "href"]),
    ("execute_js", &["get", "box", "#x"]),
    ("execute_js", &["get", "styles", "#x"]),
    ("execute_js", &["get", "styles", "#x", "color"]),
    ("execute_js", &["get", "count", "#x"]),
    ("wait_for", &["wait", "#x"]),
    ("locator", &["locator", "--role", "button"]),
    ("dom_snapshot", &["snapshot", "-i"]),
    ("dom_snapshot", &["snapshot", "-s", "#x"]),
    ("get_cached_dom", &["dom"]),
    ("find_element", &["find", "#x"]),
    ("get_pointed_element", &["pointed"]),
];

fn is_page_command(command: &Value) -> bool {
    let kind = &command["type"];
    PAGE_COMMANDS.iter().any(|(name, _)| kind == name)
}

/// The commands of a `type` that `run` sends to the plugin, with its result.
fn sent_by(plugin: &FakePlugin, kind: &str, args: &[&str]) -> (Vec<Value>, Run) {
    let before = plugin.received_of(kind).len();
    let run = plugin.cli(args);
    (plugin.received_of(kind).split_off(before), run)
}

/// A snapshot answer. `refs` are pairs of a ref and its selector; `meta` is
/// added to that of a complete snapshot by a current plugin.
fn snapshot(text: &str, refs: &[(&str, &str)], meta: Value) -> Reply {
    let mut full =
        json!({"elementCount": 9, "truncated": false, "split": false, "collapsedCount": 0});
    for (key, value) in meta.as_object().unwrap() {
        full[key] = value.clone();
    }
    json!({"snapshot": text, "refs": ref_table(refs), "allRefs": null, "meta": full}).into()
}

/// The `meta` of plugins up to 0.17.12: they do not count the rows they fold.
fn older() -> Value {
    json!({"collapsedCount": null})
}

fn ref_table(refs: &[(&str, &str)]) -> Value {
    refs.iter()
        .map(|(id, selector)| {
            let entry = json!({
                "tag": "button",
                "role": "button",
                "name": id,
                "selector": selector,
                "identity": identity(id),
                "semanticVersion": "1",
                "pageEpoch": "epoch",
            });
            (id.to_string(), entry)
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// The identity that [`ref_table`] gives the element of a ref.
fn identity(id: &str) -> String {
    format!("identity of {id}")
}

/// What the CLI stored about this window.
fn stored(plugin: &FakePlugin) -> Value {
    serde_json::from_slice(&std::fs::read(ref_cache(plugin)).unwrap()).unwrap()
}

/// The refs the CLI stored, each with its selector.
fn stored_refs(plugin: &FakePlugin) -> BTreeMap<String, String> {
    let refs = stored(plugin)["refs"].take();
    let refs = refs.as_object().unwrap().iter();
    refs.map(|(id, entry)| (id.clone(), entry["selector"].as_str().unwrap().to_string()))
        .collect()
}

/// The one file with stored refs. There is nothing else beside it but the lock.
fn ref_cache(plugin: &FakePlugin) -> PathBuf {
    let dir = plugin.dir().join(".cache/tauri-connector/refs");
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.retain(|file| !file.ends_with("refs.lock"));
    assert_eq!(files.len(), 1, "{files:?}");
    files.remove(0)
}

fn table(refs: &[(&str, &str)]) -> BTreeMap<String, String> {
    refs.iter()
        .map(|(id, selector)| (id.to_string(), selector.to_string()))
        .collect()
}

#[test]
fn a_page_error_fails_every_command() {
    const MESSAGE: &str = "Element not found: #x";
    // Plugins up to 0.17.12 pass on what the page returned, newer ones send a
    // typed failure.
    let as_result: fn() -> Reply = || json!({"error": MESSAGE, "dispatched": false}).into();
    let as_failure: fn() -> Reply = || Reply::failed("target_not_found", MESSAGE);
    for reply in [as_result, as_failure] {
        let plugin = FakePlugin::start(move |command| is_page_command(command).then(reply));
        for (kind, args) in PAGE_COMMANDS {
            let (sent, run) = sent_by(&plugin, kind, args);
            assert_eq!(sent.len(), 1, "{args:?}: {run:?}");
            assert_eq!(run.code, 1, "{args:?}: {run:?}");
            assert!(run.stderr.contains(MESSAGE), "{args:?}: {run:?}");
            assert_eq!(run.stdout, "", "{args:?}");
        }
    }
}

#[test]
fn actions_are_the_plugins_own() {
    let plugin = FakePlugin::start(|command| {
        (command["type"] == "interact").then(|| json!({"action": command["action"]}).into())
    });
    let cases: &[(&[&str], Value)] = &[
        (
            &["click", "#x"],
            json!({"action": "click", "selector": "#x"}),
        ),
        (
            &["dblclick", "#x"],
            json!({"action": "double-click", "selector": "#x"}),
        ),
        (
            &["hover", "@e1"],
            json!({"action": "hover", "selector": "@e1"}),
        ),
        (
            &["focus", "#x"],
            json!({"action": "focus", "selector": "#x"}),
        ),
        (
            &["check", "#x"],
            json!({"action": "check", "selector": "#x"}),
        ),
        (
            &["uncheck", "#x"],
            json!({"action": "uncheck", "selector": "#x"}),
        ),
        (
            &["select", "#x", "Blue"],
            json!({"action": "select", "selector": "#x", "value": "Blue"}),
        ),
        (
            &["scroll", "left", "50"],
            json!({"action": "scroll", "selector": null, "direction": "left", "distance": 50}),
        ),
        (
            &["scroll", "--selector", "#x"],
            json!({"action": "scroll", "selector": "#x", "direction": "down", "distance": 300}),
        ),
        (
            &["scrollintoview", "#x"],
            json!({"action": "scroll-into-view", "selector": "#x"}),
        ),
        (
            &["drag", "#x", "10,20"],
            json!({"action": "drag", "selector": "#x", "target_x": 10.0, "target_y": 20.0}),
        ),
    ];
    for (args, expected) in cases {
        let (sent, run) = sent_by(&plugin, "interact", args);
        assert_eq!(run.code, 0, "{args:?}: {run:?}");
        assert_eq!(run.json()["action"], expected["action"], "{args:?}");
        assert_eq!(sent.len(), 1, "{args:?}");
        for (field, value) in expected.as_object().unwrap() {
            assert_eq!(&sent[0][field], value, "{args:?}: {field}");
        }
    }
    assert!(plugin.received_of("execute_js").is_empty());
}

#[test]
fn scroll_reports_the_container_at_the_top_level() {
    let plugin = FakePlugin::start(|command| {
        (command["type"] == "interact").then(|| {
            json!({"action": "scroll", "scroll": {"source": "focus", "scrolledBy": {"x": 0, "y": 300}}})
                .into()
        })
    });
    let run = plugin.cli(&["scroll"]);
    assert_eq!(
        run.json(),
        json!({"action": "scroll", "source": "focus", "scrolledBy": {"x": 0, "y": 300}})
    );
}

#[test]
fn select_applies_each_value_and_says_how_far_it_got() {
    let plugin = FakePlugin::start(|command| {
        let value = command["value"].as_str()?;
        Some(match value {
            "nope" => Reply::not_dispatched("target_not_found", "No option nope"),
            _ => json!({"action": "select", "selected": [value]}).into(),
        })
    });
    let (sent, run) = sent_by(&plugin, "interact", &["select", "#x", "a", "b"]);
    assert_eq!(run.code, 0, "{run:?}");
    assert_eq!(sent.len(), 2);
    assert_eq!(run.json()["selected"], json!(["b"]));

    let (sent, run) = sent_by(&plugin, "interact", &["select", "#x", "a", "nope", "b"]);
    assert_eq!(run.code, 1, "{run:?}");
    assert_eq!(sent.len(), 2);
    assert!(run.stderr.contains("No option nope"), "{run:?}");
    assert!(run.stderr.contains("already selected: a"), "{run:?}");

    let (sent, run) = sent_by(&plugin, "interact", &["select", "#x"]);
    assert_ne!(run.code, 0, "{run:?}");
    assert!(sent.is_empty());
}

/// The commands that take refs, with `@e5` = `#save` and `@e6` = `#bin`.
const REF_COMMANDS: &[(&str, &[&str])] = &[
    ("interact", &["click", "@e5"]),
    ("interact", &["dblclick", "@e5"]),
    ("interact", &["hover", "@e5"]),
    ("interact", &["focus", "@e5"]),
    ("interact", &["check", "@e5"]),
    ("interact", &["uncheck", "@e5"]),
    ("interact", &["select", "@e5", "a"]),
    ("interact", &["scroll", "--selector", "@e5"]),
    ("interact", &["scrollintoview", "@e5"]),
    ("interact", &["drag", "@e5", "@e6"]),
    ("keyboard", &["fill", "@e5", "text"]),
    ("keyboard", &["type", "@e5", "text"]),
];

/// Actions that plugins up to 0.17.12 do not know.
const NEW_ACTIONS: &[&str] = &["check", "uncheck", "select", "scrollintoview"];

/// Where the page finds the element of a stored ref: under a mark that nothing
/// else has.
fn marked(script: &str) -> Reply {
    let found = ["e5", "e6"]
        .into_iter()
        .find(|id| script.contains(&identity(id)));
    json!(found.map(|id| format!("[mark={id}]"))).into()
}

/// The element of a stored ref has changed or left the page.
fn gone(_: &str) -> Reply {
    json!({"code": "stale_ref", "error": "@e5 no longer matches an element"}).into()
}

/// A plugin that has handed out two refs. It answers `by_number` to an action
/// that names one, and `by_identity` to a look for the element of a stored ref.
/// Actions on plain selectors succeed.
fn plugin_with_refs(
    is_older: bool,
    by_number: fn() -> Reply,
    by_identity: fn(&str) -> Reply,
) -> FakePlugin {
    let plugin = FakePlugin::start(move |command| match command["type"].as_str()? {
        "dom_snapshot" => Some(snapshot(
            "- button \"Save\" [ref=e5]\n- list [ref=e6]",
            &[("e5", "#save"), ("e6", "#bin")],
            if is_older { older() } else { json!({}) },
        )),
        "interact" | "keyboard" if command["selector"] == "@e5" => Some(by_number()),
        "interact" | "keyboard" => Some(json!({"done": true}).into()),
        "execute_js" => Some(by_identity(command["script"].as_str()?)),
        _ if is_older => support::older_plugin(command),
        _ => None,
    });
    let run = plugin.cli(&["snapshot", "-i"]);
    assert_eq!(run.code, 0, "{run:?}");
    plugin
}

fn not_cached() -> Reply {
    Reply::not_dispatched("ref_not_cached", "no such ref")
}

#[test]
fn a_ref_the_plugin_does_not_have_is_looked_up_by_its_stored_identity() {
    let plugin = plugin_with_refs(false, not_cached, marked);
    for (kind, args) in REF_COMMANDS {
        let (sent, run) = sent_by(&plugin, kind, args);
        assert_eq!(run.code, 0, "{args:?}: {run:?}");
        // The stored selectors, `#save` and `#bin`, may match other elements.
        let targets: Vec<_> = sent
            .iter()
            .map(|command| (&command["selector"], &command["target_selector"]))
            .collect();
        let (e5, e6) = (json!("[mark=e5]"), json!("[mark=e6]"));
        let (first, second, none) = (json!("@e5"), json!("@e6"), Value::Null);
        let expected = match args[0] {
            "drag" => [(&first, &second), (&e5, &e6)],
            _ => [(&first, &none), (&e5, &none)],
        };
        assert_eq!(targets, expected, "{args:?}");
    }
    let looks = plugin.received_of("execute_js");
    assert_eq!(looks.len(), REF_COMMANDS.len() + 1, "one for each ref");
    assert!(looks.iter().all(|look| look["read_only"] == true));

    // There is nothing to look for without a stored identity.
    let (sent, run) = sent_by(&plugin, "interact", &["drag", "@e5", "@e9"]);
    assert_eq!((sent.len(), run.code), (1, 1), "{run:?}");
    assert!(run.stderr.contains("no stored ref @e9"), "{run:?}");
}

#[test]
fn a_ref_whose_element_is_gone_reaches_no_other_one() {
    // In a shadow tree, no selector of the document leads to the mark.
    let hidden: fn(&str) -> Reply = |_| Value::Null.into();
    for by_identity in [gone, hidden] {
        for (is_older, numbers_sent) in [(false, 1), (true, 0)] {
            let plugin = plugin_with_refs(is_older, not_cached, by_identity);
            for (kind, args) in REF_COMMANDS {
                if is_older && NEW_ACTIONS.contains(&args[0]) {
                    continue;
                }
                let (sent, run) = sent_by(&plugin, kind, args);
                assert_eq!(
                    (sent.len(), run.code),
                    (numbers_sent, 1),
                    "{args:?}: {run:?}"
                );
                assert!(run.stderr.contains("stale_ref"), "{args:?}: {run:?}");
            }
        }
    }
}

#[test]
fn no_other_failure_of_a_ref_is_retried() {
    let stale: fn() -> Reply =
        || Reply::not_dispatched("stale_ref", "ref=e5 no longer matches an element");
    let unknown: fn() -> Reply = || Reply::Error("outcome_unknown: page did not answer".into());
    for reply in [stale, unknown] {
        let plugin = plugin_with_refs(false, reply, marked);
        for (kind, args) in REF_COMMANDS {
            let (sent, run) = sent_by(&plugin, kind, args);
            assert_eq!((sent.len(), run.code), (1, 1), "{args:?}: {run:?}");
        }
        assert!(plugin.received_of("execute_js").is_empty());
    }
}

/// These plugins give the same numbers to other elements with every snapshot,
/// also with one that another program takes.
#[test]
fn an_older_plugin_is_never_sent_the_number_of_a_ref() {
    let another_element: fn() -> Reply = || json!({"done": "to another element"}).into();
    let plugin = plugin_with_refs(true, another_element, marked);
    for (kind, args) in REF_COMMANDS {
        if NEW_ACTIONS.contains(&args[0]) {
            continue;
        }
        let (sent, run) = sent_by(&plugin, kind, args);
        assert_eq!((sent.len(), run.code), (1, 0), "{args:?}: {run:?}");
        assert_eq!(sent[0]["selector"], "[mark=e5]", "{args:?}");
        if args[0] == "drag" {
            assert_eq!(sent[0]["target_selector"], "[mark=e6]");
        }
    }
    // Nobody knows which element a number is that the CLI has not stored.
    for (kind, args) in [
        ("interact", &["click", "@e9"][..]),
        ("interact", &["drag", "@e5", "@e9"]),
        ("keyboard", &["fill", "@e9", "text"]),
    ] {
        let (sent, run) = sent_by(&plugin, kind, args);
        assert_eq!((sent.len(), run.code), (0, 1), "{args:?}: {run:?}");
        assert!(run.stderr.contains("no stored ref @e9"), "{run:?}");
    }
}

/// `wait` has to send them the number. It is right only as long as they have
/// not numbered their elements anew since the snapshot that the CLI stored.
#[test]
fn waiting_for_a_ref_checks_what_an_older_plugin_means_by_it() {
    let waiting = |is_older: bool, refs: &'static [(&str, &str)]| {
        let plugin = FakePlugin::start(move |command| match command["type"].as_str()? {
            "dom_snapshot" => {
                let meta = if is_older { older() } else { json!({}) };
                Some(snapshot("- button [ref=e5]", &[("e5", "#save")], meta))
            }
            "get_cached_dom" => Some(json!({"refs": ref_table(refs)}).into()),
            "wait_for" => Some(json!({"found": true}).into()),
            _ if is_older => support::older_plugin(command),
            _ => None,
        });
        plugin.cli(&["snapshot", "-i"]);
        plugin
    };
    let plugin = waiting(true, &[("e4", "#x"), ("e5", "#save")]);
    let (sent, run) = sent_by(&plugin, "wait_for", &["wait", "@e5", "--state", "hidden"]);
    assert_eq!(run.code, 0, "{run:?}");
    assert_eq!(sent[0]["selector"], "@e5");

    let renumbered: &[(&str, &str)] = &[("e5", "#bin")];
    for (refs, target, error) in [
        (renumbered, "@e5", "stale_ref"),
        (&[], "@e5", "stale_ref"),
        (&[("e9", "#x")], "@e9", "no stored ref @e9"),
    ] {
        let plugin = waiting(true, refs);
        let (sent, run) = sent_by(&plugin, "wait_for", &["wait", target]);
        assert_eq!((sent.len(), run.code), (0, 1), "{target}: {run:?}");
        assert!(run.stderr.contains(error), "{target}: {run:?}");
    }

    // A current plugin knows its own numbers best.
    let plugin = waiting(false, renumbered);
    for target in ["@e5", "@e9"] {
        let (sent, run) = sent_by(&plugin, "wait_for", &["wait", target]);
        assert_eq!((sent.len(), run.code), (1, 0), "{target}: {run:?}");
        assert_eq!(sent[0]["selector"], target);
    }
    assert!(plugin.received_of("get_cached_dom").is_empty());
}

/// They would refuse most of these in their own words. But `check` and
/// `uncheck` they know for checkboxes only, and click a switch that is on.
#[test]
fn an_older_plugin_is_never_sent_an_action_it_does_not_know() {
    let done = |command: &Value| is_page_command(command).then(|| json!({"done": true}).into());
    let current = FakePlugin::start(done);
    let older =
        FakePlugin::start(move |command| done(command).or_else(|| support::older_plugin(command)));
    let located = |action| ["locator", "--role", "switch", "--action", action];
    let actions = ["check", "uncheck", "select", "dblclick", "double_click"].map(located);
    let scrolls = ["scroll-into-view", "scroll_into_view"].map(located);
    let mut commands: Vec<&[&str]> = vec![
        &["check", "#x"],
        &["uncheck", "#x"],
        &["select", "#x", "a"],
        &["scrollintoview", "#x"],
        &["scroll"],
    ];
    commands.extend(actions.iter().chain(&scrolls).map(|args| &args[..]));
    for args in &commands {
        let run = older.cli(args);
        assert_eq!(run.code, 1, "{args:?}: {run:?}");
        for part in [
            "capability_unavailable",
            "newer than 0.17.12",
            "has 0.17.12",
        ] {
            assert!(run.stderr.contains(part), "{args:?}: {run:?}");
        }
        let run = current.cli(args);
        assert_eq!(run.code, 0, "{args:?}: {run:?}");
    }
    let page_commands = |plugin: &FakePlugin| {
        let received = plugin.received();
        received
            .iter()
            .filter(|command| is_page_command(command))
            .count()
    };
    assert_eq!(page_commands(&older), 0);
    assert_eq!(page_commands(&current), commands.len());

    for args in [
        &["click", "#x"][..],
        &["scroll", "--selector", "#x"],
        &["press", "Meta+z"],
        &located("click"),
        &["locator", "--text", "Save"],
    ] {
        let run = older.cli(args);
        assert_eq!(run.code, 0, "{args:?}: {run:?}");
    }
}

#[test]
fn a_wait_that_times_out_fails() {
    let typed: fn() -> Reply = || Reply::failed("condition_timeout", "not in time");
    let as_result: fn() -> Reply =
        || json!({"found": false, "timeout": true, "elapsedMs": 100}).into();
    for reply in [typed, as_result] {
        let plugin = FakePlugin::start(move |command| (command["type"] == "wait_for").then(reply));
        let (sent, run) = sent_by(&plugin, "wait_for", &["wait", "#x", "--timeout", "100"]);
        assert_eq!(sent[0]["timeout"], 100);
        assert_eq!(run.code, 1, "{run:?}");
        assert!(run.stderr.contains("condition_timeout"), "{run:?}");
    }
}

#[test]
fn compact_snapshots_say_what_is_missing() {
    let text = "\
# overlays: o1 \"Settings\" [modal, 400x300]
- main
  - generic
    - button \"Save\" [ref=e0]
    - list
      - listitem [ref=e1]
      - ... 6 more listitem items [collapsed-run]
      - generic [virtual-scroll, visible=10]
  - [overlay o1: shown above]
  - [subtree: table#log] (900 tokens, see subtrees[0])
# ... truncated (20 of 21+ elements shown)";
    let meta = json!({
        "truncated": true,
        "truncatedReason": "maxElements",
        "collapsedCount": 6,
        "snapshotId": "abc",
        "subtreeFiles": [
            {"label": "table#log", "path": "/logs/abc/subtree-0.txt", "estimatedTokens": 900},
            {"label": "... 6 more listitem items", "path": "/logs/abc/subtree-1.txt"},
        ],
    });
    let plugin = FakePlugin::start(move |command| {
        (command["type"] == "dom_snapshot").then(|| snapshot(text, &[("e0", "#a")], meta.clone()))
    });
    let run = plugin.cli(&["snapshot", "-i", "-c", "--max-elements", "20"]);
    assert_eq!(run.code, 0, "{run:?}");
    let structure = ["- main\n", "  - generic\n", "    - list\n"];
    let mut compact = text.to_string();
    for row in structure {
        compact = compact.replace(row, "");
    }
    assert_eq!(run.stdout, format!("{compact}\n"));
    for note in [
        "table#log (900 tokens) -> /logs/abc/subtree-0.txt",
        "... 6 more listitem items -> /logs/abc/subtree-1.txt",
        "6 similar rows are folded",
        "--no-split prints every row",
        "raise --max-elements or scope the snapshot with --selector",
    ] {
        assert!(run.stderr.contains(note), "{note}: {run:?}");
    }
}

#[test]
fn a_snapshot_says_what_an_older_plugin_cannot_do() {
    let plugin = FakePlugin::start(|command| {
        let text = "- list\n  - button [ref=e0]\n  - ... 6 more button items [collapsed-run]\n  - ... 10 more link items [collapsed-run]";
        (command["type"] == "dom_snapshot").then(|| snapshot(text, &[("e0", "#a")], older()))
    });
    let args = ["snapshot", "-i", "--no-split", "--time-budget-ms", "5000"];
    let (sent, run) = sent_by(&plugin, "dom_snapshot", &args);
    assert_eq!(run.code, 0, "{run:?}");
    assert_eq!(sent[0]["no_split"], true);
    assert_eq!(sent[0]["time_budget_ms"], 5_000);
    assert!(run.stderr.contains("16 similar rows are folded"), "{run:?}");
    assert!(run.stderr.contains("ignored --time-budget-ms"), "{run:?}");
    let needed = run.stderr.matches("newer than 0.17.12").count();
    assert_eq!(needed, 2, "{run:?}");

    let complete = FakePlugin::start(|command| {
        (command["type"] == "dom_snapshot").then(|| snapshot("- button [ref=e0]", &[], json!({})))
    });
    let run = complete.cli(&["snapshot", "-i"]);
    assert_eq!(run.stderr.trim(), "0 refs captured");
}

#[test]
fn a_snapshot_without_its_files_says_how_to_see_every_row() {
    let whole = "- button [ref=e0]";
    let folded = "- button [ref=e0]\n- ... 6 more button items [collapsed-run]";
    let needed = "needs a tauri-plugin-connector newer than 0.17.12";
    for (text, mut meta, remedy) in [
        (whole, json!({}), "--no-split prints every row".to_string()),
        (whole, older(), "--no-split prints every row".to_string()),
        (
            folded,
            older(),
            format!("printing every row with --no-split {needed}"),
        ),
    ] {
        meta["splitFailed"] = json!(true);
        let plugin = FakePlugin::start(move |command| {
            (command["type"] == "dom_snapshot").then(|| snapshot(text, &[], meta.clone()))
        });
        let run = plugin.cli(&["snapshot", "-i"]);
        assert_eq!(run.code, 0, "{run:?}");
        let expected = format!("could not write its subtree files; {remedy}\n");
        assert!(run.stderr.contains(&expected), "{expected}: {run:?}");
    }
}

#[test]
fn snapshots_store_the_refs_they_request_and_never_print_the_table() {
    let plugin = FakePlugin::start(|command| {
        (command["type"] == "dom_snapshot").then(|| {
            let mut reply = json!({
                "snapshot": "- button \"Save\" [ref=e0]",
                "refs": ref_table(&[("e0", "#save")]),
                "allRefs": ref_table(&[("e0", "#save"), ("e1", "#folded")]),
                "meta": {"elementCount": 9},
            });
            if command["include_refs"] == false {
                reply
                    .as_object_mut()
                    .unwrap()
                    .retain(|key, _| !key.contains("efs"));
            }
            reply.into()
        })
    });
    let (sent, run) = sent_by(&plugin, "dom_snapshot", &["snapshot", "-i"]);
    assert_eq!(sent[0]["include_refs"], true);
    assert_eq!(run.stdout, "- button \"Save\" [ref=e0]\n");
    assert!(run
        .stderr
        .contains("2 refs captured (1 inline, 1 in subtree files)"));
    assert_eq!(
        stored_refs(&plugin),
        table(&[("e0", "#save"), ("e1", "#folded")])
    );

    // Other modes assign no refs: nothing to ask for and nothing to replace.
    let (sent, run) = sent_by(&plugin, "dom_snapshot", &["snapshot"]);
    assert_eq!(sent[0]["include_refs"], false);
    assert!(run.stderr.contains("earlier refs were kept"), "{run:?}");
    assert_eq!(
        stored_refs(&plugin),
        table(&[("e0", "#save"), ("e1", "#folded")])
    );
}

#[test]
fn refs_of_rows_outside_the_text_come_from_the_file_beside_them() {
    let refs = std::env::temp_dir().join(format!("connector-all-refs-{}", std::process::id()));
    std::fs::write(
        &refs,
        ref_table(&[("e0", "#stale"), ("e1", "#b")]).to_string(),
    )
    .unwrap();
    let meta = json!({"allRefsPath": refs, "split": true});
    let plugin = FakePlugin::start(move |command| {
        (command["type"] == "dom_snapshot")
            .then(|| snapshot("- button [ref=e0]", &[("e0", "#a")], meta.clone()))
    });
    let run = plugin.cli(&["snapshot", "-i"]);
    assert_eq!(run.code, 0, "{run:?}");
    assert!(!run.stderr.contains("warning"), "{run:?}");
    assert_eq!(stored_refs(&plugin), table(&[("e0", "#a"), ("e1", "#b")]));

    // Plugins up to 0.17.12 write this if they have only folded rows.
    std::fs::write(&refs, "null").unwrap();
    let run = plugin.cli(&["snapshot", "-i"]);
    assert_eq!(run.code, 0, "{run:?}");
    assert!(!run.stderr.contains("warning"), "{run:?}");

    std::fs::write(&refs, "{").unwrap();
    let damaged = plugin.cli(&["snapshot", "-i"]);
    std::fs::remove_file(&refs).unwrap();
    let missing = plugin.cli(&["snapshot", "-i"]);
    for run in [damaged, missing] {
        assert_eq!(run.code, 0, "{run:?}");
        assert!(run.stderr.contains("warning"), "{run:?}");
        assert!(run.stderr.contains(refs.to_str().unwrap()), "{run:?}");
    }
}

#[test]
fn every_snapshot_adds_to_the_stored_refs_and_a_failed_one_leaves_them() {
    let plugin = FakePlugin::start(|command| {
        if command["type"] == "execute_js" {
            return Some(json!("text").into());
        }
        if command["type"] != "dom_snapshot" {
            return None;
        }
        Some(match command["selector"].as_str() {
            None if command["max_elements"] == 1 => {
                snapshot("- a", &[("e0", "#moved")], json!({"truncated": true}))
            }
            None => {
                let refs = [("e0", "#a"), ("e1", "#b")];
                snapshot("- a", &refs, json!({"snapshotId": "whole-page"}))
            }
            Some("form") => snapshot("- c", &[("e2", "#c")], json!({})),
            Some(_) => Reply::failed("target_not_found", "No element matches #gone"),
        })
    });
    let full = table(&[("e0", "#a"), ("e1", "#b")]);
    let both = table(&[("e0", "#a"), ("e1", "#b"), ("e2", "#c")]);
    plugin.cli(&["snapshot", "-i"]);
    assert_eq!(stored_refs(&plugin), full);

    let run = plugin.cli(&["snapshot", "-i", "-s", "form"]);
    assert!(run.stderr.contains("earlier refs were kept"), "{run:?}");
    assert_eq!(stored_refs(&plugin), both);
    assert_eq!(stored(&plugin)["snapshotId"], "whole-page");

    let run = plugin.cli(&["snapshot", "-i", "-s", "#gone"]);
    assert_eq!(run.code, 1, "{run:?}");
    assert!(run.stderr.contains("target_not_found"), "{run:?}");
    assert_eq!(stored_refs(&plugin), both);

    // One of the whole page adds as well: what it cuts off is still there.
    let run = plugin.cli(&["snapshot", "-i", "--max-elements", "1"]);
    assert!(!run.stderr.contains("earlier refs"), "{run:?}");
    let moved = table(&[("e0", "#moved"), ("e1", "#b"), ("e2", "#c")]);
    assert_eq!(stored_refs(&plugin), moved);
    let run = plugin.cli(&["get", "text", "@e1"]);
    assert_eq!((run.code, run.stdout.as_str()), (0, "text\n"), "{run:?}");
}

#[test]
fn every_snapshot_of_an_older_plugin_replaces_the_stored_refs() {
    let plugin = FakePlugin::start(|command| {
        if command["type"] != "dom_snapshot" {
            return support::older_plugin(command);
        }
        Some(match command["selector"].as_str() {
            _ if command["mode"] != "ai" => snapshot("- a", &[], older()),
            None => snapshot("- a", &[("e0", "#a"), ("e1", "#b")], older()),
            // It starts at e0 again.
            Some("form") => snapshot("- c", &[("e0", "#c")], older()),
            Some("main") => snapshot("- d", &[("e0", "#d"), ("e7", "#e")], older()),
            // Not an error, but nothing.
            Some(_) => snapshot("", &[], json!({"collapsedCount": null, "elementCount": 0})),
        })
    });
    plugin.cli(&["snapshot", "-i"]);
    for (args, code, note) in [
        (
            &["snapshot", "-i", "-s", "#gone"][..],
            1,
            "target_not_found: no element matches #gone",
        ),
        (&["snapshot"], 0, "earlier refs were kept"),
    ] {
        let run = plugin.cli(args);
        assert_eq!(run.code, code, "{args:?}: {run:?}");
        assert!(run.stderr.contains(note), "{args:?}: {run:?}");
        assert_eq!(stored_refs(&plugin), table(&[("e0", "#a"), ("e1", "#b")]));
    }

    let run = plugin.cli(&["snapshot", "-i", "-s", "form"]);
    assert!(!run.stderr.contains("were kept"), "{run:?}");
    assert_eq!(stored_refs(&plugin), table(&[("e0", "#c")]));
    let run = plugin.cli(&["click", "@e1"]);
    assert_eq!(run.code, 1, "{run:?}");
    assert!(run.stderr.contains("no stored ref @e1"), "{run:?}");
    assert!(plugin.received_of("interact").is_empty());

    plugin.cli(&["snapshot", "-i", "-s", "main"]);
    plugin.cli(&["snapshot", "-i"]);
    assert_eq!(stored_refs(&plugin), table(&[("e0", "#a"), ("e1", "#b")]));
}

/// A number that is known from an earlier command may be in a subtree file
/// now, where nobody sees that it means something else.
#[test]
fn a_number_that_means_another_element_now_is_reported() {
    let reports = |run: &support::Run| run.stderr.contains("Do not use earlier refs any more");
    let batch = json!([{"tool": "webview_dom_snapshot", "args": {"selector": "#x"}}]).to_string();
    let snapshots = [
        &["snapshot", "-i", "-s", "#x"][..],
        &["act", "click", "#x", "--dom"],
        &["debug", "snapshot", "--dom"],
        &["batch", &batch],
    ];
    for (is_older, identity, dom_reports) in [
        (false, identity("e1"), false),
        (true, identity("e1"), false),
        // Another program has taken a snapshot.
        (true, "another".into(), true),
    ] {
        let mut refs = ref_table(&[("e1", "#b")]);
        refs["e1"]["identity"] = json!(identity);
        let meta = if is_older { older() } else { json!({}) };
        let Reply::Result(mut dom) = snapshot("- b [ref=e1]", &[], meta.clone()) else {
            unreachable!()
        };
        dom["refs"] = refs;
        let whole = dom.clone();
        if !is_older {
            // Newer plugins send no table inside another report.
            dom.as_object_mut().unwrap().remove("refs");
        }
        let plugin = FakePlugin::start(move |command| {
            Some(match command["type"].as_str()? {
                "dom_snapshot" if command["selector"].is_null() => {
                    snapshot("- a [ref=e1]", &[("e1", "#a")], meta.clone())
                }
                "dom_snapshot" | "get_cached_dom" => whole.clone().into(),
                "debug_snapshot" => json!({"dom": dom}).into(),
                "webview_act_and_verify" => json!({"snapshot": {"dom": dom}}).into(),
                _ => return None,
            })
        });
        let first = plugin.cli(&["snapshot", "-i"]);
        assert!(!reports(&first), "{first:?}");
        let run = plugin.cli(&["dom"]);
        assert_eq!((run.code, reports(&run)), (0, dom_reports), "{run:?}");
        for args in snapshots {
            let run = plugin.cli(args);
            assert_eq!(run.code, 0, "{args:?}: {run:?}");
            assert_eq!(reports(&run), is_older, "{args:?}: {run:?}");
        }
    }

    // Nothing is stored any more that could tell what e1 was.
    let plugin = FakePlugin::start(|command| {
        let refs = [("e1", "#a")];
        let shown = if command["selector"].is_null() {
            &refs[..]
        } else {
            &[]
        };
        (command["type"] == "dom_snapshot").then(|| snapshot("- a", shown, older()))
    });
    plugin.cli(&["snapshot", "-i"]);
    plugin.cli(&["snapshot", "-i", "-s", "#text"]);
    assert_eq!(stored_refs(&plugin), table(&[]));
    let run = plugin.cli(&["snapshot", "-i"]);
    assert!(reports(&run), "{run:?}");
}

#[test]
fn refs_that_another_command_stores_at_the_same_time_are_kept() {
    let plugin = FakePlugin::start(|command| match command["type"].as_str()? {
        "dom_snapshot" => Some(snapshot("- a", &[("e0", "#a")], json!({}))),
        "find_element" => {
            let refs = ref_table(&[("e1", "#b")]);
            Some(json!({"count": 1, "elements": [], "refs": refs}).into())
        }
        _ => None,
    });
    plugin.cli(&["snapshot", "-i"]);
    // The other command is about to add e2 to the refs it has read.
    let file = ref_cache(&plugin);
    let mut others = stored(&plugin);
    others["refs"]["e2"] = ref_table(&[("e2", "#c")])["e2"].take();
    let lock = std::fs::File::open(file.with_file_name("refs.lock")).unwrap();
    lock.lock().unwrap();

    let command = plugin.command(&["find", "#b"]);
    let find = std::thread::spawn(move || support::run(command));
    while plugin.received_of("find_element").is_empty() && !find.is_finished() {
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(200));
    std::fs::write(&file, others.to_string()).unwrap();
    drop(lock);
    let run = find.join().unwrap();
    assert_eq!(run.code, 0, "{run:?}");
    let all = table(&[("e0", "#a"), ("e1", "#b"), ("e2", "#c")]);
    assert_eq!(stored_refs(&plugin), all);
}

#[test]
fn find_prints_a_bounded_list_and_stores_the_refs_of_its_matches() {
    let plugin = FakePlugin::start(|command| match command["type"].as_str()? {
        "dom_snapshot" => Some(snapshot("- a", &[("e0", "#a")], json!({}))),
        "find_element" => Some(
            json!({
                "count": 3,
                "truncated": true,
                "elements": [{"tag": "li", "ref": "e1"}, {"tag": "li", "ref": "e2"}],
                "refs": ref_table(&[("e1", "#b"), ("e2", "#c")]),
            })
            .into(),
        ),
        _ => None,
    });
    plugin.cli(&["snapshot", "-i"]);
    let (sent, run) = sent_by(&plugin, "find_element", &["find", "li", "--limit", "2"]);
    assert_eq!(sent[0]["limit"], 2);
    assert_eq!(
        run.json(),
        json!({
            "count": 3,
            "truncated": true,
            "elements": [{"tag": "li", "ref": "e1"}, {"tag": "li", "ref": "e2"}],
        })
    );
    assert_eq!(
        stored_refs(&plugin),
        table(&[("e0", "#a"), ("e1", "#b"), ("e2", "#c")])
    );

    // Plugins up to 0.17.12 return every match, and no refs.
    let older = FakePlugin::start(|command| {
        let matches = json!([{"tag": "li"}, {"tag": "li"}, {"tag": "li"}]);
        (command["type"] == "find_element").then(|| json!({"count": 3, "elements": matches}).into())
    });
    let run = older.cli(&["find", "li", "--limit", "2"]);
    assert_eq!(
        run.json(),
        json!({"count": 3, "truncated": true, "elements": [{"tag": "li"}, {"tag": "li"}]})
    );
}

#[test]
fn many_commands_that_store_refs_at_once_lose_none() {
    let plugin = FakePlugin::start(|command| {
        let refs = ref_table(&[(command["selector"].as_str()?, "#x")]);
        let found = json!({"count": 1, "elements": [], "refs": refs});
        (command["type"] == "find_element").then(|| found.into())
    });
    let ids = ["e0", "e1", "e2", "e3", "e4", "e5", "e6", "e7"];
    let runs = ids.map(|id| {
        let command = plugin.command(&["find", id]);
        std::thread::spawn(move || support::run(command))
    });
    for run in runs {
        let run = run.join().unwrap();
        assert_eq!(run.code, 0, "{run:?}");
    }
    assert_eq!(stored_refs(&plugin), table(&ids.map(|id| (id, "#x"))));
}

#[test]
fn saved_snapshots_are_those_of_the_connected_app() {
    let plugin = FakePlugin::start(|_| None);
    let session = plugin.app_dir().join("snapshots/0b6e");
    std::fs::create_dir_all(&session).unwrap();
    for (file, text) in [
        ("meta.json", r#"{"files": [{"name": "subtree-0.txt"}]}"#),
        ("layout.txt", "- main"),
        ("subtree-0.txt", "- table"),
    ] {
        std::fs::write(session.join(file), text).unwrap();
    }
    for (args, stdout) in [
        (&["snapshots", "list"][..], "0b6e -- 1 subtree files\n"),
        (&["snapshots", "read", "0b6e"], "- main\n"),
        (&["snapshots", "read", "0b6e", "subtree-0.txt"], "- table\n"),
    ] {
        let run = plugin.cli(args);
        assert_eq!(run.stdout, stdout, "{args:?}: {run:?}");
    }
    let run = plugin.cli(&["snapshots", "read", "gone"]);
    assert_eq!(run.code, 1, "{run:?}");
}

#[test]
fn a_damaged_ref_file_stops_no_command_and_the_next_snapshot_replaces_it() {
    let plugin = plugin_with_refs(false, not_cached, marked);
    std::fs::write(ref_cache(&plugin), "{\"refs\": ").unwrap();
    let damaged = plugin.dir().join("damaged");
    std::fs::hard_link(ref_cache(&plugin), &damaged).unwrap();

    let run = plugin.cli(&["click", "#x"]);
    assert_eq!(run.code, 0, "{run:?}");
    let run = plugin.cli(&["click", "@e5"]);
    assert_eq!(run.code, 1, "{run:?}");
    assert!(run.stderr.contains("ref_not_cached"), "{run:?}");
    assert!(run.stderr.contains("is invalid"), "{run:?}");

    let run = plugin.cli(&["snapshot", "-i"]);
    assert_eq!(run.code, 0, "{run:?}");
    assert_eq!(
        stored_refs(&plugin),
        table(&[("e5", "#save"), ("e6", "#bin")])
    );
    // The new file took the place of the old one, which was never written to:
    // a command that is reading it cannot see half of the new refs.
    assert_eq!(std::fs::read_to_string(damaged).unwrap(), "{\"refs\": ");
}

#[test]
fn get_reads_the_named_value_only() {
    let plugin = FakePlugin::start(|command| {
        (command["type"] == "execute_js").then(|| json!("rgb(1, 2, 3)").into())
    });
    for (args, script) in [
        (
            &["get", "attr", "#x", "data-id"][..],
            r#"getAttribute("data-id")"#,
        ),
        (
            &["get", "styles", "#x", "backgroundColor"],
            r#"getPropertyValue("background-color")"#,
        ),
        (
            &["get", "styles", "#x", "--Gap"],
            r#"getPropertyValue("--Gap")"#,
        ),
    ] {
        let (sent, run) = sent_by(&plugin, "execute_js", args);
        assert_eq!(run.stdout, "rgb(1, 2, 3)\n", "{args:?}: {run:?}");
        assert!(sent[0]["script"].as_str().unwrap().contains(script));
        // Or a page that does not answer would block the window.
        assert_eq!(sent[0]["read_only"], true, "{args:?}");
    }
    // A global flag in the place of the name is still a flag.
    let args = ["get", "styles", "#x", "--window-id", "settings"];
    let (sent, _) = sent_by(&plugin, "execute_js", &args);
    assert_eq!(sent[0]["window_id"], "settings");
    for args in [
        &["get", "attr", "#x"][..],
        &["get", "text"],
        &["get", "colour", "#x"],
        &["scroll", "dwon"],
    ] {
        let sent = plugin.received().len();
        let run = plugin.cli(args);
        assert_ne!(run.code, 0, "{args:?}: {run:?}");
        let mut sent = plugin.received().split_off(sent);
        sent.retain(is_page_command);
        assert!(sent.is_empty(), "{args:?}: {sent:?}");
    }
}

/// `act --dom` and a search in a `batch`, for example, print refs without what
/// it takes to store them.
#[test]
fn get_asks_a_current_plugin_about_a_ref_that_is_not_stored() {
    let start = |is_older: bool| {
        FakePlugin::start(move |command| match command["type"].as_str()? {
            "get_cached_dom" => Some(json!({"refs": ref_table(&[("e7", "#save")])}).into()),
            "execute_js" => Some(json!("Save").into()),
            _ if is_older => support::older_plugin(command),
            _ => None,
        })
    };
    let (current, older) = (start(false), start(true));
    let (sent, run) = sent_by(&current, "execute_js", &["get", "text", "@e7"]);
    assert_eq!((run.code, run.stdout.as_str()), (0, "Save\n"), "{run:?}");
    let script = sent[0]["script"].as_str().unwrap();
    assert!(script.contains(&identity("e7")), "{script}");
    // Or the question would make every ref of the page usable.
    assert_eq!(current.received_of("get_cached_dom")[0]["max_chars"], 0);

    // An older one may have given the number to another element by now.
    for (plugin, target) in [(&current, "@e9"), (&older, "@e7")] {
        let (sent, run) = sent_by(plugin, "execute_js", &["get", "text", target]);
        assert_eq!((sent.len(), run.code), (0, 1), "{target}: {run:?}");
        assert!(run.stderr.contains("ref_not_cached"), "{target}: {run:?}");
    }
}

#[test]
fn dom_prints_a_bounded_amount_even_with_an_older_plugin() {
    let plugin = FakePlugin::start(|command| {
        (command["type"] == "get_cached_dom").then(|| {
            json!({
                "window_id": "main",
                "html": "<p>".repeat(100_000),
                "text_content": "é".repeat(20_001),
                "snapshot": "- main",
                "refs": ref_table(&[("e0", "#a")]),
            })
            .into()
        })
    });
    let (sent, run) = sent_by(&plugin, "get_cached_dom", &["dom"]);
    assert_eq!(run.code, 0, "{run:?}");
    assert_eq!(sent[0]["max_chars"], 20_000);
    assert_eq!(sent[0]["include_html"], false);
    assert_eq!(
        run.json(),
        json!({
            "window_id": "main",
            "text_content": "é".repeat(20_000),
            "snapshot": "- main",
            "truncated": true,
            "lengths": {"snapshot": 6, "text_content": 20_001, "html": 300_000},
        })
    );
    assert!(run.stderr.contains("--max-chars 0"), "{run:?}");

    let everything = ["dom", "--max-chars", "0", "--html"];
    let (sent, run) = sent_by(&plugin, "get_cached_dom", &everything);
    assert!(sent[0]["max_chars"].as_u64().unwrap() > 1_000_000);
    assert_eq!(sent[0]["include_html"], true);
    assert_eq!(run.stderr, "");
    let dom = run.json();
    assert_eq!(dom["html"], "<p>".repeat(100_000));
    assert_eq!(dom["text_content"], "é".repeat(20_001));
    assert_eq!(dom["truncated"], false);
}

/// A cut `[ref=e12` would name another element.
#[test]
fn dom_cuts_a_snapshot_of_an_older_plugin_between_rows() {
    let rows = "- a [ref=e1]\n- \u{e9} [ref=e12]\n- c";
    let plugin = FakePlugin::start(move |command| {
        (command["type"] == "get_cached_dom").then(|| json!({"snapshot": rows}).into())
    });
    for (max_chars, whole_rows) in [
        ("11", ""),
        ("23", "- a [ref=e1]"),
        ("28", "- a [ref=e1]\n- \u{e9} [ref=e12]"),
        ("30", rows),
    ] {
        let dom = plugin.cli(&["dom", "--max-chars", max_chars]).json();
        assert_eq!(dom["snapshot"], whole_rows, "{max_chars}");
        assert_eq!(dom["truncated"], whole_rows != rows, "{max_chars}");
        assert_eq!(dom["lengths"]["snapshot"], 30);
    }
}

/// What `dom` prints may come from a snapshot of another program.
#[test]
fn dom_stores_the_refs_it_prints() {
    let dom = |cached: &Value, options: &[&str]| {
        let cached = cached.clone();
        let plugin = FakePlugin::start(move |command| match command["type"].as_str()? {
            "dom_snapshot" => Some(snapshot("- a", &[("e1", "#a"), ("e2", "#b")], json!({}))),
            "get_cached_dom" => Some(cached.clone().into()),
            _ => None,
        });
        plugin.cli(&["snapshot", "-i"]);
        let run = plugin.cli(&[&["dom"], options].concat());
        assert_eq!(run.code, 0, "{run:?}");
        assert!(run.json()["refs"].is_null(), "{run:?}");
        stored_refs(&plugin)
    };
    let current = json!({
        "snapshot": "- c [ref=e3, pressed]",
        "refs": ref_table(&[("e3", "#c")]),
        "lengths": {},
    });
    let all = table(&[("e1", "#a"), ("e2", "#b"), ("e3", "#c")]);
    assert_eq!(dom(&current, &[]), all);

    // Plugins up to 0.17.12 start at e0 again, so these are other elements. A
    // number that the output does not show keeps the meaning it was shown with.
    let older = json!({
        "snapshot": "- z [ref=e12]\n- x [ref=e1]",
        "html": "<i data-connector-ref=\"e12\"></i><i data-connector-ref=\"e2\"></i>",
        "refs": ref_table(&[("e1", "#x"), ("e2", "#y"), ("e12", "#z")]),
    });
    let rows = table(&[("e1", "#x"), ("e2", "#b"), ("e12", "#z")]);
    assert_eq!(dom(&older, &[]), rows);
    let marks = table(&[("e1", "#x"), ("e2", "#y"), ("e12", "#z")]);
    assert_eq!(dom(&older, &["--html"]), marks);
    // This ends the page's source after the e1 of e12, and in the second row.
    let cut = table(&[("e1", "#a"), ("e2", "#b"), ("e12", "#z")]);
    assert_eq!(dom(&older, &["--html", "--max-chars", "25"]), cut);
    // After a snapshot that assigned none, the stored ones are still right.
    let without = json!({"snapshot": "- a", "refs": {}});
    assert_eq!(dom(&without, &[]), table(&[("e1", "#a"), ("e2", "#b")]));
}
