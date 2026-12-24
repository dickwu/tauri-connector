//! Screenshots of the built CLI against a fake plugin: the same file, the same
//! report and the same handling of refs whatever the flags are.

mod support;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{json, Value};
use support::{older_plugin, FakePlugin, Reply, Run};

// The first bytes of an image, which tell its type, and the same in base64.
const PNG: (&[u8], &str) = (b"\x89PNG\r\n\x1a\n", "iVBORw0KGgo=");
const JPEG: (&[u8], &str) = (b"\xff\xd8\xff\xe0", "/9j/4A==");
const WEBP: (&[u8], &str) = (b"RIFF\0\0\0\0WEBP", "UklGRgAAAABXRUJQ");

/// Every way to ask for a screenshot, with what it shows and whether the
/// WebSocket `screenshot` command takes it.
const SHOTS: &[(&[&str], &str, bool)] = &[
    (&[], "full", false),
    (&["--bring-to-front"], "full", false),
    (&["--source", "webview_native"], "full", false),
    (&["--redaction", "required"], "full", false),
    (&["--annotate"], "full", true),
    (&["--selector", "#save"], "element", true),
    (
        &["--selector", "#save", "--source", "auto"],
        "element",
        false,
    ),
    (&["--target", r##"{"css":"#save"}"##], "element", false),
];

/// The image in the format that was asked for.
fn image(command: &Value) -> &'static str {
    let format = command["args"]["format"]
        .as_str()
        .or(command["format"].as_str());
    match format {
        Some("jpeg") => JPEG.1,
        Some("webp") => WEBP.1,
        _ => PNG.1,
    }
}

/// How a plugin answers the commands a screenshot needs.
fn camera(command: &Value) -> Option<Reply> {
    if command["operation"] == "webview_screenshot" {
        let report = json!({
            "artifactId": "fake-instance:artifact:1",
            "captureSource": "webview_native",
            "image": {"widthPx": 800, "heightPx": 600, "mimeType": "image/png"},
            "viewport": {"widthCss": 400.0, "heightCss": 300.0, "devicePixelRatio": 2.0},
            "storage": "protected_memory",
            "base64": image(command),
        });
        return Some(report.into());
    }
    match command["type"].as_str()? {
        "window_focus" => Some(json!({"windowId": "main", "focused": true}).into()),
        "screenshot" => {
            let report = json!({
                "base64": image(command),
                "mimeType": "image/png",
                "width": 800,
                "height": 600,
                "method": "xcap",
                "captureSource": "window_native",
            });
            Some(report.into())
        }
        _ => None,
    }
}

/// The screenshot commands received so far, of either kind.
fn shots(plugin: &FakePlugin) -> Vec<Value> {
    let mut commands = plugin.received();
    commands.retain(|command| {
        command["type"] == "screenshot" || command["operation"] == "webview_screenshot"
    });
    commands
}

fn screenshot(plugin: &FakePlugin, flags: &[&str]) -> Run {
    plugin.cli(&[&["screenshot"], flags].concat())
}

fn keys(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir).unwrap();
    entries.map(|entry| entry.unwrap().path()).collect()
}

#[test]
fn no_flag_changes_which_file_is_written_or_what_is_recorded() {
    let plugin = FakePlugin::start(camera);
    let dir = plugin.app_dir().join("artifacts").join("screenshots");
    let mut artifact_keys: Option<Vec<String>> = None;
    for (flags, kind, legacy) in SHOTS {
        let before = shots(&plugin).len();
        let run = screenshot(&plugin, flags);
        assert_eq!(run.code, 0, "{flags:?}: {run:?}");
        assert!(!run.stdout.contains("iVBOR"), "{flags:?}: {run:?}");
        assert_eq!(shots(&plugin).len(), before + 1, "{flags:?}");
        let sent = &shots(&plugin)[before];
        assert_eq!(sent["type"] == "screenshot", *legacy, "{flags:?}: {sent}");

        let report = run.json();
        let path = Path::new(report["path"].as_str().unwrap());
        assert_eq!(path.parent(), Some(&*dir), "{flags:?}");
        assert_eq!(std::fs::read(path).unwrap(), PNG.0, "{flags:?}");
        assert_eq!(report["exportedPath"], report["path"]);
        assert_eq!(
            (&report["width"], &report["height"]),
            (&json!(800), &json!(600))
        );

        let artifact = &report["artifact"];
        let expected = artifact_keys
            .get_or_insert_with(|| keys(artifact).iter().map(|key| key.to_string()).collect());
        assert_eq!(&keys(artifact), expected, "{flags:?}");
        assert_eq!(artifact["captureKind"], *kind, "{flags:?}");
        assert_eq!(artifact["path"], report["path"]);
        let stem = path.file_stem().unwrap().to_str().unwrap();
        assert_eq!(artifact["artifactId"], format!("shot_{stem}"));
        let whole = ["viewport", "full_window"].contains(&artifact["source"].as_str().unwrap());
        assert_eq!(whole, *kind == "full", "{flags:?}: {}", artifact["source"]);
    }
    assert_eq!(files_in(&dir).len(), SHOTS.len());

    // `artifacts list` reads this file in the app.
    let manifest = std::fs::read_to_string(plugin.app_dir().join("artifacts/manifest.jsonl"));
    let manifest = manifest.unwrap();
    let rows: Vec<Value> = manifest
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), SHOTS.len());
    assert_eq!(plugin.received_of("window_focus").len(), 1);
}

#[test]
fn a_second_instance_saves_where_all_instances_do() {
    let plugin = FakePlugin::start_in("app/instances/123", camera);
    let artifacts = plugin.dir().join("app").join("artifacts");
    let mut saved = Vec::new();
    for flags in [&[][..], &["--source", "auto"], &["--annotate"]] {
        let run = screenshot(&plugin, flags);
        assert_eq!(run.code, 0, "{flags:?}: {run:?}");
        let path = run.json()["path"].as_str().unwrap().to_owned();
        assert_eq!(
            Path::new(&path).parent(),
            Some(&*artifacts.join("screenshots"))
        );
        saved.push(path);
    }
    let manifest = std::fs::read_to_string(artifacts.join("manifest.jsonl")).unwrap();
    let listed: Vec<Value> = manifest
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["path"].clone())
        .collect();
    assert_eq!(listed, saved);
    assert!(files_in(&plugin.app_dir()).is_empty());

    // Its snapshots are its own.
    let session = plugin.app_dir().join("snapshots").join("abc");
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(session.join("layout.txt"), "the page").unwrap();
    let run = plugin.cli(&["snapshots", "read", "abc"]);
    assert_eq!((run.code, run.stdout.trim()), (0, "the page"), "{run:?}");
}

#[test]
fn a_prune_at_the_same_time_does_not_lose_the_new_entry() {
    let plugin = FakePlugin::start(camera);
    let artifacts = plugin.app_dir().join("artifacts");
    let list = artifacts.join("manifest.jsonl");
    std::fs::create_dir_all(&artifacts).unwrap();
    let lock = std::fs::File::create(artifacts.join("manifest.lock")).unwrap();
    lock.lock().unwrap();
    let mut command = plugin.command(&["screenshot"]);
    let mut shot = command.stdout(Stdio::null()).spawn().unwrap();
    let screenshots = artifacts.join("screenshots");
    while !screenshots.is_dir() || files_in(&screenshots).is_empty() {
        assert!(shot.try_wait().unwrap().is_none(), "no file was written");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Time enough for an entry that does not wait for the prune.
    std::thread::sleep(Duration::from_millis(200));
    std::fs::write(&list, "{\"id\":\"kept\"}\n").unwrap();
    drop(lock);
    assert!(shot.wait().unwrap().success());
    let list = std::fs::read_to_string(list).unwrap();
    assert_eq!(list.lines().count(), 2, "{list}");
}

#[test]
fn a_list_that_stays_locked_costs_only_the_entry() {
    let plugin = FakePlugin::start(camera);
    let artifacts = plugin.app_dir().join("artifacts");
    std::fs::create_dir_all(&artifacts).unwrap();
    let lock = std::fs::File::create(artifacts.join("manifest.lock")).unwrap();
    lock.lock().unwrap();
    // A command that waits for as long as it takes fails here, not hangs.
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(20));
        drop(lock);
    });
    let run = screenshot(&plugin, &[]);
    assert_eq!(run.code, 0, "{run:?}");
    let saved = run.json()["path"].as_str().unwrap().to_owned();
    assert_eq!(std::fs::read(saved).unwrap(), PNG.0);
    assert!(run.stderr.contains("is locked by another"), "{run:?}");
}

#[test]
fn an_existing_file_stays_unless_overwrite_is_given() {
    let plugin = FakePlugin::start(camera);
    let existing = plugin.dir().join("shot.png");
    for (flags, ..) in SHOTS {
        std::fs::write(&existing, "mine").unwrap();
        let run = screenshot(&plugin, &[&["shot.png"], *flags].concat());
        assert_eq!(run.code, 0, "{flags:?}: {run:?}");
        assert_eq!(std::fs::read(&existing).unwrap(), b"mine", "{flags:?}");
        let report = run.json();
        assert_eq!(report["resolvedFromCollision"], true, "{flags:?}");
        assert_eq!(report["requestedPath"], "shot.png", "{flags:?}");
        let written = plugin.dir().join(report["path"].as_str().unwrap());
        assert_ne!(written, existing);
        assert_eq!(std::fs::read(&written).unwrap(), PNG.0, "{flags:?}");
        // Whoever may read other new files may read it too.
        let permissions = |file: &Path| std::fs::metadata(file).unwrap().permissions();
        assert_eq!(permissions(&written), permissions(&existing), "{flags:?}");

        let run = screenshot(&plugin, &[&["shot.png", "--overwrite"], *flags].concat());
        assert_eq!(run.code, 0, "{flags:?}: {run:?}");
        assert_eq!(run.json()["overwrote"], true, "{flags:?}");
        assert_eq!(std::fs::read(&existing).unwrap(), PNG.0, "{flags:?}");
    }
}

#[test]
fn the_app_is_told_where_a_file_is() {
    // It has another working directory than the caller.
    let plugin = FakePlugin::start(|command| match command["type"].as_str()? {
        "artifact_read" => Some(json!({"path": command["artifact"]}).into()),
        "artifact_compare" => Some(json!({"passed": true}).into()),
        _ => camera(command),
    });
    for (flags, name) in [
        (&["before.png"][..], "before.png"),
        (&["--output-dir", "shots", "--annotate"], ""),
    ] {
        let run = screenshot(&plugin, flags);
        assert_eq!(run.code, 0, "{flags:?}: {run:?}");
        let list = plugin.app_dir().join("artifacts").join("manifest.jsonl");
        let list = std::fs::read_to_string(list).unwrap();
        let entry: Value = serde_json::from_str(list.lines().last().unwrap()).unwrap();
        let path = Path::new(entry["path"].as_str().unwrap());
        assert!(path.is_absolute() && path.ends_with(name), "{entry}");
        assert_eq!(std::fs::read(path).unwrap(), PNG.0);
        assert_eq!(run.json()["path"], entry["path"]);
    }

    let is_the_file = |sent: &Value| {
        let path = Path::new(sent.as_str().unwrap());
        assert!(path.is_absolute(), "{sent}");
        assert_eq!(std::fs::read(path).unwrap(), PNG.0);
    };
    let run = plugin.cli(&["artifacts", "show", "before.png"]);
    assert_eq!(run.code, 0, "{run:?}");
    is_the_file(&plugin.received_of("artifact_read")[0]["artifact"]);
    let run = plugin.cli(&["artifacts", "compare", "before.png", "shot_after"]);
    assert_eq!(run.code, 0, "{run:?}");
    let compared = &plugin.received_of("artifact_compare")[0];
    is_the_file(&compared["before"]);
    assert_eq!(compared["after"], "shot_after");
}

#[test]
fn a_file_that_cannot_be_written_fails() {
    let plugin = FakePlugin::start(camera);
    std::fs::write(plugin.dir().join("file"), "").unwrap();
    for flags in [
        &["file/shot.png"][..],
        &["file/shot.png", "--source", "auto"],
    ] {
        let run = screenshot(&plugin, flags);
        assert_eq!((run.code, &*run.stdout), (1, ""), "{run:?}");
        assert!(run.stderr.contains("export_failed"), "{run:?}");
    }
}

#[test]
fn an_image_that_cannot_be_decoded_fails() {
    for (sent, says) in [
        ("not an image", "not valid base64"),
        // The end of it is missing.
        ("iVBORw0KGg", "not valid base64"),
        ("", "no image data"),
    ] {
        let plugin = FakePlugin::start(move |command| {
            let Some(Reply::Result(mut report)) = camera(command) else {
                return None;
            };
            report["base64"] = json!(sent);
            Some(report.into())
        });
        for flags in [&["shot.png"][..], &["shot.png", "--annotate"]] {
            let run = screenshot(&plugin, flags);
            assert_eq!((run.code, &*run.stdout), (1, ""), "{sent:?}: {run:?}");
            assert!(run.stderr.contains(says), "{sent:?}: {run:?}");
            assert!(!plugin.dir().join("shot.png").exists(), "{sent:?}");
        }
    }
}

#[test]
fn the_extension_decides_the_format() {
    let plugin = FakePlugin::start(camera);
    for (flags, bytes) in [
        (&["a.jpg"][..], JPEG.0),
        (&["b.webp", "--source", "auto"], WEBP.0),
        (&["c.jpeg", "--selector", "#save"], JPEG.0),
        (&["d.png", "--annotate"], PNG.0),
    ] {
        let run = screenshot(&plugin, flags);
        assert_eq!(run.code, 0, "{flags:?}: {run:?}");
        assert_eq!(std::fs::read(plugin.dir().join(flags[0])).unwrap(), bytes);
    }
    // A dot does not make a file name.
    let run = screenshot(&plugin, &["release-1.2"]);
    assert_eq!(run.code, 0, "{run:?}");
    assert_eq!(files_in(&plugin.dir().join("release-1.2")).len(), 1);
}

#[test]
fn a_quality_is_sent_only_when_it_was_given() {
    // The app has the same default, and warns that WebP ignores a quality.
    let plugin = FakePlugin::start(camera);
    for (flags, quality) in [
        (&["--format", "webp"][..], Value::Null),
        (&["--format", "webp", "--annotate"], Value::Null),
        (&["--quality", "60"], json!(60)),
        (&["--quality", "60", "--annotate"], json!(60)),
    ] {
        let run = screenshot(&plugin, flags);
        assert_eq!(run.code, 0, "{flags:?}: {run:?}");
        let sent = shots(&plugin).pop().unwrap();
        let args = sent.get("args").unwrap_or(&sent);
        assert_eq!(args["quality"], quality, "{flags:?}: {sent}");
    }
}

#[test]
fn an_image_in_another_format_than_asked_for_is_named_for_what_it_is() {
    let plugin = FakePlugin::start(|command| {
        let mut command = command.clone();
        if command["type"] == "inspection" {
            command["args"]["format"] = json!("png");
        }
        camera(&command)
    });
    let run = screenshot(&plugin, &["--format", "webp"]);
    let report = run.json();
    assert!(report["path"].as_str().unwrap().ends_with(".png"));
    assert_eq!(report["artifact"]["format"], "png");

    let run = screenshot(&plugin, &["shot.webp"]);
    assert_eq!(run.code, 0, "{run:?}");
    assert!(run.stderr.contains("sent a png image"), "{run:?}");
}

/// A plugin whose snapshot stored `@e5` in the CLI. It answers a screenshot of
/// `@e5` with `by_number`, and a look for the stored element with `by_identity`.
fn plugin_with_a_ref(is_older: bool, by_number: fn() -> Reply, by_identity: Value) -> FakePlugin {
    let plugin = FakePlugin::start(move |command| {
        match command["type"].as_str() {
            Some("dom_snapshot") => {
                let entry = json!({"tag": "button", "name": "Save", "selector": "#save", "identity": "the button"});
                let refs = json!({"e5": entry});
                return Some(json!({"snapshot": "- button", "refs": refs, "meta": {}}).into());
            }
            Some("execute_js") => {
                assert!(command["script"].as_str()?.contains("the button"));
                return Some(by_identity.clone().into());
            }
            _ => {}
        }
        if asked_for(command) == "@e5" {
            return Some(by_number());
        }
        camera(command).or_else(|| older_plugin(command).filter(|_| is_older))
    });
    let run = plugin.cli(&["snapshot", "-i"]);
    assert_eq!(run.code, 0, "{run:?}");
    plugin
}

/// What a screenshot command wants to see.
fn asked_for(command: &Value) -> &str {
    let selector = command["args"]["selector"].as_str();
    selector
        .or(command["selector"].as_str())
        .unwrap_or_default()
}

#[test]
fn a_ref_means_the_stored_element_for_every_pipeline() {
    let lost: fn() -> Reply = || Reply::not_dispatched("ref_not_cached", "no such ref");
    // The number belongs to something else by now.
    let another: fn() -> Reply = || json!({"base64": JPEG.1}).into();
    let gone: fn() -> Reply = || Reply::not_dispatched("stale_ref", "the element is gone");
    let marked = json!("[mark=1]");
    let nowhere = json!({"code": "stale_ref", "error": "the element is gone"});
    for (is_older, by_number, by_identity, sent, code) in [
        (false, lost, &marked, &["@e5", "[mark=1]"][..], 0),
        (true, another, &marked, &["[mark=1]"], 0),
        (false, gone, &marked, &["@e5"], 1),
        (false, lost, &nowhere, &["@e5"], 1),
        (true, another, &nowhere, &[], 1),
    ] {
        let plugin = plugin_with_a_ref(is_older, by_number, by_identity.clone());
        for flags in [
            &["--selector", "@e5"][..],
            &["--selector", "@e5", "--source", "webview_native"],
        ] {
            let before = shots(&plugin).len();
            let run = screenshot(&plugin, flags);
            assert_eq!(run.code, code, "{flags:?}: {run:?}");
            let commands = shots(&plugin).split_off(before);
            let asked: Vec<&str> = commands.iter().map(asked_for).collect();
            assert_eq!(asked, sent, "{flags:?}: {run:?}");
            if code == 0 {
                assert_eq!(run.json()["artifact"]["selector"], "@e5", "{flags:?}");
            } else {
                assert!(run.stderr.contains("the element is gone"), "{run:?}");
            }
        }
    }
}

/// Plugins up to 0.17.12 draw the numbers of their newest snapshot, which may
/// be another program's, and each on the first element that has ever had it.
#[test]
fn a_label_by_an_older_plugin_means_the_element_it_is_on_or_none() {
    let place = |x: f64| json!({"x": x, "y": 10.25, "width": 80.0, "height": 20});
    let refs = |owner: &str, ids: &[&str]| {
        let entry = |id: &&str| {
            let identity = format!("{owner} {id}");
            let entry = json!({"tag": "a", "name": "", "selector": "a", "identity": identity});
            (id.to_string(), entry)
        };
        Value::Object(ids.iter().map(entry).collect())
    };
    let labels = ["e1", "e2", "e3"].map(|id| json!({"ref": id, "rectCssPx": place(1.0)}));
    let start = |is_older: bool, answers: bool| {
        let mut picture = json!({"base64": PNG.1, "annotated": true, "annotations": labels});
        if !is_older {
            picture["notAnnotated"] = json!({"count": 0});
        }
        FakePlugin::start(move |command| {
            Some(match command["type"].as_str()? {
                "dom_snapshot" => {
                    let refs = refs("own", &["e1", "e2", "e3", "e4"]);
                    json!({"snapshot": "- a", "refs": refs, "meta": {}}).into()
                }
                "screenshot" => picture.clone().into(),
                "get_cached_dom" if !answers => Reply::Error("the page is busy".into()),
                "get_cached_dom" => json!({"refs": refs("newest", &["e1", "e2"])}).into(),
                "execute_js" => {
                    let script = command["script"].as_str()?;
                    if script.starts_with('[') {
                        let order = script.find("newest e1")?..script.find("newest e2")?;
                        assert!(!order.is_empty() && script.ends_with(",null]"), "{script}");
                        assert_eq!(command["read_only"], true);
                        return Some(json!([place(1.4), place(70.0), null]).into());
                    }
                    let (_, call) = script.split_once("resolveRef(\"")?;
                    match call.split_once('"')?.0 {
                        "" => json!({"code": "stale_ref", "error": "no such element"}).into(),
                        identity => json!(identity).into(),
                    }
                }
                _ => return older_plugin(command).filter(|_| is_older),
            })
        })
    };

    let batch = |args: Value| json!([{"tool": "webview_screenshot", "args": args}]).to_string();
    let here = batch(json!({"annotate": true}));
    let beside = batch(json!({"annotate": true, "windowId": "side"}));
    for (args, window) in [
        (&["screenshot", "shot.png", "--annotate"][..], "main"),
        (&["batch", &here], "main"),
        (&["batch", &beside], "side"),
    ] {
        for (is_older, answers, unsure, texts) in [
            (true, true, "@e2, @e3 ", ["newest e1", "", "", "own e4"]),
            (true, false, "@e1, @e2, @e3 ", ["", "", "", "own e4"]),
            (false, true, "", ["own e1", "own e2", "own e3", "own e4"]),
        ] {
            let plugin = start(is_older, answers);
            let on = |args: &[&str]| plugin.cli(&[&["--window-id", window], args].concat());
            on(&["snapshot", "-i"]);
            let run = plugin.cli(args);
            assert_eq!(run.code, 0, "{args:?}: {run:?}");
            assert!(run.stdout.contains("rectCssPx"), "{args:?}: {run:?}");
            assert!(!run.stdout.contains("newest"), "{args:?}: {run:?}");
            let warned = run.stderr.contains(&format!("warning: {unsure}"));
            assert_eq!(warned, !unsure.is_empty(), "{args:?}: {run:?}");
            let remedy = run.stderr.contains("newer than 0.17.12 draws each label");
            assert_eq!(remedy, warned, "{args:?}: {run:?}");
            assert_eq!(run.stderr.contains("busy"), !answers, "{args:?}: {run:?}");
            assert_eq!(run.stderr.contains("earlier refs"), is_older, "{run:?}");

            let asked = plugin.received_of("get_cached_dom").into_iter();
            let looked = plugin.received_of("execute_js").into_iter();
            let windows: Vec<Value> = asked
                .chain(looked)
                .map(|c| c["window_id"].clone())
                .collect();
            let requests = usize::from(is_older) + usize::from(is_older && answers);
            assert_eq!(windows, vec![json!(window); requests], "{args:?}");

            for (id, text) in ["@e1", "@e2", "@e3", "@e4"].iter().zip(texts) {
                let run = on(&["get", "text", id]);
                assert_eq!(run.stdout.trim(), text, "{args:?}, {id}: {run:?}");
                assert_eq!(run.stderr.contains("stale_ref"), text.is_empty(), "{run:?}");
            }
        }
    }

    // Whoever gets numbers that could not be stored has to know.
    let plugin = start(true, true);
    plugin.cli(&["snapshot", "-i"]);
    let lock = plugin.dir().join(".cache/tauri-connector/refs/refs.lock");
    std::fs::remove_file(&lock).unwrap();
    std::fs::create_dir(&lock).unwrap();
    let run = screenshot(&plugin, &["shot.png", "--annotate"]);
    assert_eq!(run.code, 1, "{run:?}");
    assert!(run.stderr.contains("ref cache"), "{run:?}");
    let path = run.json()["path"].as_str().unwrap().to_string();
    assert_eq!(std::fs::read(path).unwrap(), PNG.0);
}

#[test]
fn attempts_the_app_made_are_not_multiplied() {
    for (attempts, captures) in [(Some(3), 1), (None, 3)] {
        let plugin = FakePlugin::start(move |command| {
            (command["operation"] == "webview_screenshot").then(|| {
                let mut error = json!({
                    "code": "capture_context_changed",
                    "message": "the page kept changing",
                    "stage": "capturing",
                });
                if let Some(attempts) = attempts {
                    error["attempts"] = json!(attempts);
                }
                Reply::Error(error.to_string())
            })
        });
        for flags in [&[][..], &["--source", "auto"]] {
            let before = shots(&plugin).len();
            let run = screenshot(&plugin, flags);
            assert_eq!(run.code, 1, "{run:?}");
            assert!(run.stderr.contains("the page kept changing"), "{run:?}");
            assert_eq!(shots(&plugin).len(), before + captures, "{flags:?}");
        }
    }
}

#[test]
fn a_dropped_connection_is_retried_once_and_named() {
    for flags in [&[][..], &["--source", "auto"], &["--selector", "#save"]] {
        let calls = AtomicUsize::new(0);
        let once = FakePlugin::start(move |command| {
            let reply = camera(command)?;
            let first = calls.fetch_add(1, Ordering::Relaxed) == 0;
            Some(if first { Reply::Drop } else { reply })
        });
        let run = screenshot(&once, flags);
        assert_eq!(run.code, 0, "{flags:?}: {run:?}");
        assert_eq!(shots(&once).len(), 2, "{flags:?}");

        let always = FakePlugin::start(|command| camera(command).map(|_| Reply::Drop));
        let run = screenshot(&always, flags);
        assert_eq!(run.code, 1, "{flags:?}: {run:?}");
        assert_eq!(shots(&always).len(), 2, "{flags:?}");
        assert!(run.stderr.contains("connection_failed"), "{run:?}");
        assert!(run.stderr.contains("connection to the app dropped"));
        assert!(!run.stderr.contains("reload"), "{run:?}");
    }
}

#[test]
fn a_host_without_protected_captures_gets_the_old_renderer_unless_a_flag_needs_one() {
    let plugin = FakePlugin::start(|command| {
        if command["operation"] == "webview_screenshot" {
            let error = json!({"code": "unauthorized", "message": "token"});
            return Some(Reply::Error(error.to_string()));
        }
        older_plugin(command).or_else(|| camera(command))
    });
    let run = screenshot(&plugin, &["shot.png"]);
    assert_eq!(run.code, 0, "{run:?}");
    assert!(run.stderr.contains("legacy_renderer"), "{run:?}");
    assert_eq!(run.json()["warnings"][0]["code"], "legacy_renderer");
    assert_eq!(plugin.received_of("screenshot").len(), 1);

    let run = screenshot(&plugin, &["other.png", "--source", "auto"]);
    assert_eq!(run.code, 1, "{run:?}");
    assert!(run.stderr.contains("unauthorized"), "{run:?}");
    assert_eq!(plugin.received_of("screenshot").len(), 1);
}

#[test]
fn a_plugin_that_names_its_pipeline_needs_no_explanation() {
    for pipeline in ["inspection", "legacy"] {
        let plugin = FakePlugin::start(move |command| {
            if command["operation"] == "webview_screenshot" {
                let error = json!({"code": "unauthorized", "message": "token"});
                return Some(Reply::Error(error.to_string()));
            }
            let Some(Reply::Result(mut report)) = camera(command) else {
                return None;
            };
            report["pipeline"] = json!(pipeline);
            Some(report.into())
        });
        let run = screenshot(&plugin, &[]);
        assert_eq!((run.code, &*run.stderr), (0, ""), "{run:?}");
        assert_eq!(run.json()["pipeline"], pipeline);
    }
}

#[test]
fn when_both_renderers_fail_both_reasons_are_given() {
    let plugin = FakePlugin::start(|command| {
        if command["operation"] == "webview_screenshot" {
            let error = json!({"code": "unauthorized", "message": "token"});
            return Some(Reply::Error(error.to_string()));
        }
        (command["type"] == "screenshot")
            .then(|| Reply::failed("capture_failed", "the window is minimized"))
    });
    let run = screenshot(&plugin, &[]);
    assert_eq!((run.code, &*run.stdout), (1, ""), "{run:?}");
    assert!(run.stderr.contains("unauthorized"), "{run:?}");
    assert!(run.stderr.contains("the window is minimized"), "{run:?}");
}

#[test]
fn an_image_that_had_to_shrink_is_reported() {
    let downscale = json!({"applied": true, "reason": "capture_budget", "scale": 0.5});
    let shrunk = downscale.clone();
    let plugin = FakePlugin::start(move |command| {
        let Some(Reply::Result(mut report)) = camera(command) else {
            return None;
        };
        let warning = json!({"code": "capture_downscaled", "message": "it was too large"});
        report["downscale"] = shrunk.clone();
        report["warnings"] = json!([warning]);
        Some(report.into())
    });
    for (flags, ..) in SHOTS {
        let run = screenshot(&plugin, flags);
        assert_eq!(run.code, 0, "{flags:?}: {run:?}");
        let report = run.json();
        assert_eq!(report["downscale"], downscale, "{flags:?}");
        assert_eq!(report["artifact"]["downscale"], downscale, "{flags:?}");
        assert_eq!(report["warnings"][0]["code"], "capture_downscaled");
        let says = "capture_downscaled: it was too large";
        assert!(run.stderr.contains(says), "{flags:?}: {run:?}");
    }
}

#[test]
fn a_window_that_stays_behind_is_reported() {
    let plugin = FakePlugin::start(|command| {
        if command["type"] == "window_focus" {
            let report = json!({"windowId": "main", "focused": false, "focusError": "refused"});
            return Some(report.into());
        }
        camera(command)
    });
    for args in [
        &["screenshot", "--bring-to-front"][..],
        &["windows", "focus"],
    ] {
        let run = plugin.cli(args);
        assert_eq!(run.code, 0, "{args:?}: {run:?}");
        assert!(
            run.stderr.contains("did not get the focus (refused)"),
            "{run:?}"
        );
    }

    // Without the window there is nothing to capture.
    let plugin = FakePlugin::start(|command| match command["type"].as_str()? {
        "window_focus" => Some(Reply::not_dispatched("invalid_arguments", "no such window")),
        _ => camera(command),
    });
    let run = screenshot(&plugin, &["--bring-to-front"]);
    assert_eq!(run.code, 1, "{run:?}");
    assert!(shots(&plugin).is_empty());
}

#[test]
fn invalid_image_options_are_refused_before_anything_is_sent() {
    let plugin = FakePlugin::start(camera);
    for (flags, code) in [
        (&["--format", "gif"][..], 2),
        (&["--quality", "0"], 2),
        (&["--quality", "101"], 2),
        (&["--max-width", "0"], 2),
        (&["shot.gif"], 1),
        (&["--target", "not json"], 1),
    ] {
        let run = screenshot(&plugin, flags);
        assert_eq!(run.code, code, "{flags:?}: {run:?}");
    }
    assert!(shots(&plugin).is_empty());
}
