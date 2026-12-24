//! The built server against fake apps.

mod support;

use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};
use support::{identity, listen_again, listener, port_of, App, Mcp, Project};

/// Numbers may lose their type on the way, nothing else may change.
fn same(sent: &Value, expected: &Value) -> bool {
    match (sent, expected) {
        (Value::Object(sent), Value::Object(expected)) => {
            sent.len() == expected.len()
                && expected
                    .iter()
                    .all(|(key, value)| sent.get(key).is_some_and(|sent| same(sent, value)))
        }
        (Value::Number(sent), Value::Number(expected)) => sent.as_f64() == expected.as_f64(),
        _ => sent == expected,
    }
}

#[tokio::test]
async fn every_tool_call_becomes_its_command() {
    let table: Vec<Value> = serde_json::from_str(include_str!("tool-commands.json")).unwrap();
    let project = Project::new();
    // Handles in the table belong to this instance.
    let app = App::start("table", "i");
    let mut mcp = Mcp::start(
        &project.dir,
        &[("TAURI_CONNECTOR_PORT", app.port.to_string())],
    );
    mcp.initialize("2025-11-25").await;
    for call in &table {
        let name = call["tool"].as_str().unwrap();
        let result = mcp.call(name, call["args"].clone()).await;
        let sent = app.received();
        let expected = match &call["command"] {
            Value::Null => vec![],
            command if command["type"] == "bridge_status" => vec![],
            command if command["operation"] == "app_identity" => vec![],
            command => vec![command.clone()],
        };
        assert!(
            sent.len() == expected.len()
                && sent
                    .iter()
                    .zip(&expected)
                    .all(|(sent, expected)| same(sent, expected)),
            "{name} {} sent {sent:?}, not {expected:?}",
            call["args"]
        );
        if name != "batch_actions" {
            assert_ne!(result["isError"], true, "{name}: {result}");
        }
    }
    // Every tool on the list has at least one row.
    let list = mcp.request("tools/list", json!({})).await;
    for tool in list["result"]["tools"].as_array().unwrap() {
        assert!(
            table.iter().any(|call| call["tool"] == tool["name"]),
            "{} is not in tool-commands.json",
            tool["name"]
        );
    }
}

#[tokio::test]
async fn a_restarted_app_is_found_again() {
    let project = Project::new();
    let app = App::start("shop", "first");
    let port = app.port;
    // Taken now, so that the restarted app is where the scan looks.
    let scanned = listener();
    let range = port_of(&scanned).to_string();
    project.record(&app);
    let mut mcp = Mcp::start(&project.dir, &[("TAURI_CONNECTOR_PORT_RANGE", range)]);
    mcp.text("ipc_get_backend_state", json!({})).await;
    assert_eq!(app.received(), [json!({"type": "backend_state"})]);

    // On the same port.
    app.stop().await;
    let app = App::on(listen_again(port).await, "shop", "second");
    mcp.text("ipc_get_backend_state", json!({})).await;
    assert_eq!(app.received().len(), 1);

    // On another port, which only its new record tells.
    app.stop().await;
    let app = App::start("shop", "third");
    assert_ne!(app.port, port);
    project.record(&app);
    mcp.text("ipc_get_backend_state", json!({})).await;
    assert_eq!(app.received().len(), 1);

    // On another port, without a record.
    app.stop().await;
    std::fs::remove_file(project.record_file()).unwrap();
    let app = App::on(scanned, "shop", "fourth");
    mcp.text("ipc_get_backend_state", json!({})).await;
    assert_eq!(app.received().len(), 1);
    let status = mcp
        .text("driver_session", json!({"action": "status"}))
        .await;
    assert_eq!(
        status,
        format!(
            "Connected to shop (dev.example.shop) at 127.0.0.1:{}",
            app.port
        )
    );
}

#[tokio::test]
async fn another_app_never_takes_the_place_of_the_selected_one() {
    let project = Project::new();
    let app = App::start("shop", "first");
    let port = app.port;
    project.record(&app);
    let mut mcp = Mcp::start(&project.dir, &[]);
    mcp.text("ipc_get_backend_state", json!({})).await;

    app.stop().await;
    std::fs::remove_file(project.record_file()).unwrap();
    let other = App::on(listen_again(port).await, "bank", "other");
    let (code, error) = mcp.failure("ipc_get_backend_state", json!({})).await;
    assert_eq!(code, "app_not_found");
    assert!(
        error.contains("dev.example.shop") && error.contains("dev.example.bank"),
        "{error}"
    );
    assert_eq!(other.received(), Vec::<Value>::new());
    let status = mcp
        .text("driver_session", json!({"action": "status"}))
        .await;
    assert!(status.starts_with("Not connected"), "{status}");

    // Only on request.
    let start = json!({"action": "start", "port": port});
    let started = mcp.text("driver_session", start).await;
    assert!(started.contains("dev.example.bank"), "{started}");
    mcp.text("ipc_get_backend_state", json!({})).await;
    assert_eq!(other.received().len(), 1);
}

#[tokio::test]
async fn neither_does_another_app_of_its_workspace() {
    let project = Project::new();
    // Started as target/debug/<app>, both name the workspace as their project.
    let shop = App::in_project(listener(), &project.dir, "shop", "shop-1");
    let bank = App::in_project(listener(), &project.dir, "bank", "bank-1");
    project.record(&shop);
    project.record_as(".connector-2.json", &bank);
    let mut mcp = Mcp::start(&project.dir, &[]);
    let start = json!({"action": "start", "port": shop.port});
    mcp.text("driver_session", start).await;
    let click = json!({"action": "click", "selector": "#pay"});
    mcp.text("webview_interact", click.clone()).await;
    assert_eq!((shop.received().len(), bank.received().len()), (1, 0));

    shop.stop().await;
    let (code, error) = mcp.failure("webview_interact", click).await;
    assert_eq!(code, "app_not_found", "{error}");
    assert_eq!(bank.received(), Vec::<Value>::new());
    let status = mcp
        .text("driver_session", json!({"action": "status"}))
        .await;
    assert!(
        status.contains("looks for shop (dev.example.shop)"),
        "{status}"
    );
}

#[tokio::test]
async fn a_refusal_tells_two_checkouts_of_an_app_apart() {
    let project = Project::new();
    let worktree = Project::new();
    let app = App::in_project(listener(), &project.dir, "shop", "main-1");
    let port = app.port;
    project.record(&app);
    let mut mcp = Mcp::start(&project.dir, &[]);
    mcp.text("ipc_get_backend_state", json!({})).await;

    app.stop().await;
    let other = App::in_project(listen_again(port).await, &worktree.dir, "shop", "fix-1");
    let (code, error) = mcp.failure("ipc_get_backend_state", json!({})).await;
    assert_eq!(code, "app_not_found", "{error}");
    assert_eq!(other.received(), Vec::<Value>::new());
    for (before, checkout) in [
        ("no running instance of", &project),
        ("now belongs to", &worktree),
    ] {
        let folder = checkout.dir.canonicalize().unwrap();
        let named = format!("{before} shop (dev.example.shop) in {}", folder.display());
        assert!(error.contains(&named), "{error}");
    }
}

#[tokio::test]
async fn a_paused_app_is_not_exchanged_for_another() {
    let mut cases = Vec::new();
    for place in ["same port", "port from the environment", "new port"] {
        // Another app, and another instance of the same one.
        for other in ["bank", "shop"] {
            cases.push(pause_the_selected_app(place, other));
        }
    }
    futures_util::future::join_all(cases).await;
}

/// Stopped in a debugger, an app keeps its port but says nothing there.
async fn pause_the_selected_app(place: &str, other: &str) {
    let case = format!("{place}, {other} runs");
    let click = json!({"action": "click", "selector": "#pay"});
    let project = Project::new();
    let mut shop = App::start("shop", "shop-1");
    let other = App::start(other, "other");
    let mut env = Vec::new();
    if place == "port from the environment" {
        env.push(("TAURI_CONNECTOR_PORT", shop.port.to_string()));
    }
    project.record(&shop);
    let mut mcp = Mcp::start(&project.dir, &env);
    mcp.text("webview_interact", click.clone()).await;
    assert_eq!(shop.received().len(), 1, "{case}");

    // The only record leads to the other one, unless shop has a new port.
    project.record(&other);
    if place == "new port" {
        shop.stop().await;
        shop = App::start("shop", "shop-2");
        project.record_as(".connector-2.json", &shop);
    }
    let (port, identity) = (shop.port, shop.identity.clone());
    shop.stop().await;
    let paused = listen_again(port).await;
    let (code, error) = mcp.failure("webview_interact", click.clone()).await;
    assert_eq!(code, "connection_failed", "{case}: {error}");
    let named = format!("shop (dev.example.shop) at 127.0.0.1:{port} does not answer");
    assert!(error.contains(&named), "{case}: {error}");
    let advice = "Start the app if it is not running";
    assert!(error.contains(advice), "{case}: {error}");
    let start = json!({"action": "start"});
    let (code, error) = mcp.failure("driver_session", start).await;
    assert_eq!(code, "connection_failed", "{case}: {error}");

    // It goes on.
    drop(paused);
    let shop = App::with_identity(listen_again(port).await, identity, |_| None);
    mcp.text("webview_interact", click).await;
    let clicks = (shop.received().len(), other.received().len());
    assert_eq!(clicks, (1, 0), "{case}");
}

#[tokio::test]
async fn a_restarted_app_is_found_although_its_old_port_is_silent() {
    let mut cases = vec![quit_beside_a_paused_app("127.0.0.1", true)];
    // This is the same machine, but it does not look like it. Nobody knows
    // which processes run on another one.
    if cfg!(unix) {
        cases.push(quit_beside_a_paused_app("127.1", false));
    }
    futures_util::future::join_all(cases).await;
}

/// The selected app quits, and a paused one has its port afterwards.
async fn quit_beside_a_paused_app(host: &str, found: bool) {
    let project = Project::new();
    let mut quits = identity("shop", "shop-1");
    // No process has this id.
    quits["pid"] = json!(u32::MAX - 1);
    let shop = App::with_identity(listener(), quits, |_| None);
    let bank = App::start("bank", "bank-1");
    project.record(&bank);
    let mut mcp = Mcp::start(&project.dir, &[]);
    let port = shop.port;
    let start = json!({"action": "start", "host": host, "port": port});
    mcp.text("driver_session", start).await;
    shop.stop().await;
    let _paused = listen_again(port).await;

    // It can be shop again, so `start` does not go on to the next app.
    let start = json!({"action": "start"});
    let (code, error) = mcp.failure("driver_session", start).await;
    assert_eq!(code, "connection_failed", "{host}: {error}");

    let shop = App::start("shop", "shop-2");
    project.record(&shop);
    let click = json!({"action": "click", "selector": "#pay"});
    let result = mcp.call("webview_interact", click).await;
    assert_eq!(result["isError"] != true, found, "{host}: {result}");
    let clicks = (shop.received().len(), bank.received().len());
    assert_eq!(clicks, (usize::from(found), 0), "{host}");
}

/// An app that wants a token, or whose plugin is too old, does not say who it
/// is. All that is known of it is its port.
#[tokio::test]
async fn an_app_without_a_name_is_not_exchanged_for_another() {
    let nameless = |listener| {
        App::answering(listener, "shop", "shop-1", |command| {
            let error = json!({"code": "unauthorized", "message": "authToken required"});
            (command["operation"] == "app_identity").then(|| json!({ "error": error.to_string() }))
        })
    };
    let clicks = |app: &App| {
        let received = app.received().into_iter();
        received
            .filter(|command| command["type"] == "interact")
            .count()
    };
    let click = json!({"action": "click", "selector": "#delete"});
    for elsewhere in [false, true] {
        let project = Project::new();
        let shop = nameless(listener());
        let port = shop.port;
        let mut mcp = Mcp::start(&project.dir, &[]);
        let start = |port: u16| json!({"action": "start", "port": port});
        mcp.text("driver_session", start(port)).await;
        mcp.text("webview_interact", click.clone()).await;
        assert_eq!(clicks(&shop), 1);

        shop.stop().await;
        let bank = if elsewhere {
            App::start("bank", "bank-1")
        } else {
            App::on(listen_again(port).await, "bank", "bank-1")
        };
        project.record(&bank);
        let (code, error) = mcp.failure("webview_interact", click.clone()).await;
        assert_eq!(code, "app_not_found", "{error}");
        let gone = format!("no running instance of the app at 127.0.0.1:{port}");
        assert!(error.contains(&gone), "{error}");
        assert_eq!(clicks(&bank), 0, "elsewhere: {elsewhere}");

        if elsewhere {
            let shop = nameless(listen_again(port).await);
            mcp.text("webview_interact", click.clone()).await;
            assert_eq!((clicks(&shop), clicks(&bank)), (1, 0));
        } else {
            // Only on request.
            mcp.text("driver_session", start(port)).await;
            mcp.text("webview_interact", click.clone()).await;
            assert_eq!(clicks(&bank), 1);
        }
    }

    // The environment asks for whatever runs on a port.
    let project = Project::new();
    let shop = nameless(listener());
    let port = shop.port;
    let env = [("TAURI_CONNECTOR_PORT", port.to_string())];
    let mut mcp = Mcp::start(&project.dir, &env);
    mcp.text("webview_interact", click.clone()).await;
    shop.stop().await;
    let bank = App::on(listen_again(port).await, "bank", "bank-1");
    mcp.text("webview_interact", click).await;
    assert_eq!(clicks(&bank), 1);
}

#[tokio::test]
async fn driver_session_chooses_an_app_and_stays_with_it() {
    let project = Project::new();
    let shop = App::start("shop", "shop-1");
    let bank = App::start("bank", "bank-1");
    project.record(&shop);
    let mut mcp = Mcp::start(&project.dir, &[]);
    let status = mcp
        .text("driver_session", json!({"action": "status"}))
        .await;
    assert_eq!(status, "Not connected");
    mcp.text("ipc_get_backend_state", json!({})).await;
    assert_eq!(shop.received().len(), 1);

    // The other app has no record here: only its port leads to it.
    let start = json!({"action": "start", "port": bank.port, "app_instance_id": "bank-1"});
    mcp.text("driver_session", start).await;
    mcp.text("ipc_get_backend_state", json!({})).await;
    assert_eq!((shop.received().len(), bank.received().len()), (0, 1));

    // A failed attempt changes nothing.
    let gone = port_of(&listener());
    let start = json!({"action": "start", "port": gone});
    let (code, _) = mcp.failure("driver_session", start).await;
    assert_eq!(code, "connection_failed");
    mcp.text("ipc_get_backend_state", json!({})).await;
    assert_eq!((shop.received().len(), bank.received().len()), (0, 1));

    // Neither do a pause and a restart.
    let port = bank.port;
    mcp.text("driver_session", json!({"action": "stop"})).await;
    bank.stop().await;
    let bank = App::on(listen_again(port).await, "bank", "bank-2");
    let started = mcp.text("driver_session", json!({"action": "start"})).await;
    assert!(started.contains("dev.example.bank"), "{started}");
    mcp.text("ipc_get_backend_state", json!({})).await;
    assert_eq!((shop.received().len(), bank.received().len()), (0, 1));

    // When it is gone for good, `start` finds what else runs here.
    bank.stop().await;
    let started = mcp.text("driver_session", json!({"action": "start"})).await;
    assert!(started.contains("dev.example.shop"), "{started}");
}

#[tokio::test]
async fn a_silent_port_does_not_hold_up_other_calls() {
    let project = Project::new();
    let app = App::start("shop", "shop-1");
    project.record(&app);
    let mut mcp = Mcp::start(&project.dir, &[]);
    mcp.text("ipc_get_backend_state", json!({})).await;

    let silent = listener();
    let start = json!({"action": "start", "port": port_of(&silent)});
    let stuck = mcp.send_call("driver_session", start).await;
    // Give the attempt time to begin.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let quick = mcp.send_call("ipc_get_backend_state", json!({})).await;
    let first = mcp.receive().await;
    assert_eq!(first["id"], quick, "{first}");
    assert_ne!(first["result"]["isError"], true);
    let second = mcp.receive().await;
    assert_eq!(second["id"], stuck);
    assert_eq!(second["result"]["isError"], true, "{second}");
}

#[tokio::test]
async fn some_calls_need_no_app() {
    let project = Project::new();
    let app = App::start("shop", "shop-1");
    let range = ("TAURI_CONNECTOR_PORT_RANGE", app.port.to_string());
    let mut mcp = Mcp::start(&project.dir, &[range]);
    mcp.initialize("2025-11-25").await;
    let guide = mcp.text("get_setup_instructions", json!({})).await;
    assert!(guide.contains(env!("CARGO_PKG_VERSION")), "{guide}");
    let devices = mcp.text("list_devices", json!({})).await;
    let devices: Value = serde_json::from_str(&devices).unwrap();
    assert_eq!(devices["count"], 1);
    let device = &devices["devices"][0];
    assert_eq!(device["port"], app.port);
    assert_eq!(device["appId"], "dev.example.shop");
    assert_eq!(device["appInstanceId"], "shop-1");

    app.stop().await;
    let devices = mcp.text("list_devices", json!({})).await;
    assert_eq!(devices, r#"{"count":0,"devices":[],"unverified":[]}"#);
    // A mistake is named even when no app runs.
    let (code, error) = mcp.failure("read_logs", json!({"last": 5})).await;
    assert_eq!(code, "invalid_arguments");
    assert!(error.starts_with("unknown argument 'last' for read_logs; valid"));
    let (code, _) = mcp.failure("no_such_tool", json!({})).await;
    assert_eq!(code, "unsupported_feature");
    let (code, error) = mcp.failure("read_logs", json!({})).await;
    assert_eq!(code, "app_not_found", "{error}");
    let result = mcp.call("read_logs", json!({})).await;
    assert_eq!(
        result["structuredContent"]["outcome"]["execution"],
        "not_dispatched"
    );
}

#[tokio::test]
async fn older_plugins_are_told_apart() {
    let project = Project::new();
    // As plugins up to 0.17.12 do.
    let app = App::answering(listener(), "old", "old-1", |command| {
        if command["type"] == "bridge_status" {
            let status = json!({"inspectionProtocolVersion": 1, "pluginVersion": "0.17.12"});
            return Some(json!({ "result": status }));
        }
        command["args"].get("maxBytes").map(|_| {
            let error = json!({"code": "invalid_arguments", "message": "unknown field"});
            json!({ "error": error.to_string() })
        })
    });
    let mut mcp = Mcp::start(
        &project.dir,
        &[("TAURI_CONNECTOR_PORT", app.port.to_string())],
    );
    for (tool, args) in [
        ("read_logs", json!({"sinceMark": "m"})),
        (
            "webview_search_snapshot",
            json!({"pattern": "a", "fresh": true}),
        ),
        (
            "webview_interact",
            json!({"action": "check", "selector": "#a"}),
        ),
        (
            "webview_locator",
            json!({"role": "switch", "action": "check"}),
        ),
        (
            "ipc_execute_command",
            json!({"command": "a", "windowId": "b"}),
        ),
        ("workflow_run", json!({"spec": {}})),
    ] {
        let (code, error) = mcp.failure(tool, args).await;
        assert_eq!(code, "capability_unavailable", "{tool}: {error}");
        assert!(error.contains("update it and restart the app"), "{error}");
        assert_eq!(app.received(), Vec::<Value>::new(), "{tool} was sent");
    }
    // The size limit of screenshots is ours, so the capture goes on without it.
    let args = json!({"source": "auto"});
    mcp.text("webview_screenshot", args.clone()).await;
    assert_eq!(app.received().last().unwrap()["args"], args);
    // A limit that the caller set is not dropped.
    let args = json!({"source": "auto", "maxBytes": 5000});
    let (code, _) = mcp.failure("webview_screenshot", args).await;
    assert_eq!(code, "invalid_arguments");
    assert_eq!(app.received().len(), 1);
}

#[tokio::test]
async fn a_batch_runs_its_calls_and_reports_each() {
    let project = Project::new();
    let app = App::answering(listener(), "shop", "shop-1", |command| {
        (command["type"] == "interact").then(|| {
            json!({ "error": "covered", "outcome": {
                "execution": "not_dispatched", "verification": "not_requested", "effect": "none",
                "error": {"code": "not_actionable", "stage": "resolving", "message": "covered"}
            } })
        })
    });
    let mut mcp = Mcp::start(
        &project.dir,
        &[("TAURI_CONNECTOR_PORT", app.port.to_string())],
    );
    let spec = json!({"stopOnError": false, "actions": [
        {"tool": "ipc_get_backend_state"},
        {"tool": "webview_interact", "args": {"action": "click", "selector": "#a"}},
        {"tool": "read_logs", "args": {"last": 5}},
        {"tool": "list_devices"},
        {"tool": "workflow_run", "args": {"spec": {}}},
        {"tool": "batch_actions", "args": {"actions": []}},
        {"tool": "driver_session", "args": {"action": "stop"}},
    ]});
    let result = mcp.call("batch_actions", spec).await;
    assert_eq!(result["isError"], true);
    let text = result["content"][0]["text"].as_str().unwrap();
    let report: Value = serde_json::from_str(text).unwrap();
    let codes: Vec<_> = report["logs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|log| log["outcome"]["error"]["code"].as_str().unwrap_or("ok"))
        .collect();
    assert_eq!(
        codes,
        [
            "ok",
            "not_actionable",
            "invalid_arguments",
            "ok",
            "unsupported_feature",
            "unsupported_feature",
            "unsupported_feature"
        ]
    );
    let sent = app.received();
    assert_eq!(sent.len(), 2, "{sent:?}");
}

#[tokio::test]
async fn every_protocol_version_completes_its_handshake() {
    let project = Project::new();
    let app = App::start("shop", "shop-1");
    for version in ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"] {
        let mut mcp = Mcp::start(
            &project.dir,
            &[("TAURI_CONNECTOR_PORT", app.port.to_string())],
        );
        let result = mcp.initialize(version).await;
        assert_eq!(result["protocolVersion"], version);
        assert_eq!(
            result["capabilities"],
            json!({"tools": {"listChanged": false}})
        );
        assert_eq!(result["serverInfo"]["name"], "tauri-connector");
        assert_eq!(result["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
        assert!(result["instructions"]
            .as_str()
            .is_some_and(|text| !text.is_empty()));
        let meta = &result["_meta"]["dev.tauri-connector/project"];
        assert_eq!(meta["requested"], Value::Null);
        assert_eq!(meta["served"], Value::Null);
        assert_eq!(mcp.request("ping", json!({})).await["result"], json!({}));
        let list = mcp.request("tools/list", json!({})).await;
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 48);
        let result = mcp.call("bridge_status", json!({})).await;
        assert_eq!(result["content"][0]["type"], "text");
        assert_eq!(
            result.get("structuredContent").is_some(),
            version >= "2025-06-18",
            "{version}"
        );
        let unknown = mcp.request("resources/list", json!({})).await;
        assert_eq!(unknown["error"]["code"], -32601);
    }
    // A version from the future or the past: the client decides.
    let mut mcp = Mcp::start(&project.dir, &[("TAURI_CONNECTOR_PROJECT", "R2".into())]);
    let result = mcp.initialize("1900-01-01").await;
    assert_eq!(result["protocolVersion"], "2025-11-25");
    let meta = &result["_meta"]["dev.tauri-connector/project"];
    assert_eq!(meta["requested"], "R2");
}

#[tokio::test]
async fn json_rpc_batches_are_answered_where_the_version_has_them() {
    let project = Project::new();
    let app = App::start("shop", "shop-1");
    let env = [("TAURI_CONNECTOR_PORT", app.port.to_string())];
    let batch = json!([
        {"jsonrpc": "2.0", "id": "a", "method": "ping"},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": "b", "method": "tools/call",
            "params": {"name": "ipc_get_backend_state"}},
        {"jsonrpc": "2.0", "id": "c", "method": "initialize", "params": {}},
        7,
    ])
    .to_string();
    for version in ["2025-11-25", "2025-06-18", "2024-11-05"] {
        let mut mcp = Mcp::start(&project.dir, &env);
        mcp.initialize(version).await;
        mcp.send(&batch).await;
        let reply = mcp.receive().await;
        assert_eq!(reply["error"]["code"], -32600, "{version}");
        assert_eq!(reply["id"], Value::Null);
    }

    let mut mcp = Mcp::start(&project.dir, &env);
    mcp.send(&batch).await;
    let early = mcp.receive().await;
    assert_eq!(early["error"]["code"], -32600, "no version agreed yet");
    mcp.initialize("2025-03-26").await;
    mcp.send(&batch).await;
    let replies = mcp.receive().await;
    let mut replies = replies.as_array().unwrap().clone();
    replies.sort_by_key(|reply| reply["id"].to_string());
    let kinds: Vec<_> = replies
        .iter()
        .map(|reply| (reply["id"].clone(), reply["error"]["code"].as_i64()))
        .collect();
    assert_eq!(
        kinds,
        [
            (json!("a"), None),
            (json!("b"), None),
            (json!("c"), Some(-32600)),
            (json!(null), Some(-32600)),
        ]
    );
    mcp.send("[]").await;
    assert_eq!(mcp.receive().await["error"]["code"], -32600);
    // Nothing answers a batch of notifications, so the next reply is the ping's.
    mcp.send(r#"[{"jsonrpc":"2.0","method":"notifications/initialized"}]"#)
        .await;
    assert_eq!(mcp.request("ping", json!({})).await["result"], json!({}));
    mcp.send("{").await;
    assert_eq!(mcp.receive().await["error"]["code"], -32700);
}

/// The app answers all the same, because a command that it has cannot be taken
/// back.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_call_gets_no_reply() {
    let project = Project::new();
    let (answer, answers) = std::sync::mpsc::channel();
    let answers = Mutex::new(answers);
    let app = App::answering(listener(), "shop", "shop-1", move |command| {
        if command["type"] == "console_logs" {
            let _ = tokio::task::block_in_place(|| answers.lock().unwrap().recv());
        }
        None
    });
    let env = [("TAURI_CONNECTOR_PORT", app.port.to_string())];
    // The second round is what 2026-07-28 requires, basic/transports/stdio
    // #cancellation: servers "MUST NOT send any further messages for it".
    for stateless in [false, true] {
        let mut mcp = Mcp::start(&project.dir, &env);
        mcp.stateless = stateless;
        if !stateless {
            mcp.initialize("2025-11-25").await;
        }
        let id = mcp.send_call("read_logs", json!({})).await;
        while app.received().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let cancel = json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": {"requestId": id}});
        mcp.send(&cancel.to_string()).await;
        // Once this is answered, the server has read the cancel.
        mcp.request("tools/list", json!({})).await;
        answer.send(()).unwrap();
        // The connection goes on.
        mcp.text("ipc_get_backend_state", json!({})).await;
        assert_eq!(app.received().len(), 1);
        let late = mcp.finish().await;
        assert!(late.is_empty(), "{late:?}");
    }
}

// What 2026-07-28 requires of a server on stdio, by the page of
// modelcontextprotocol.io/specification/2026-07-28 that says so. What holds for
// every transport is tested in connector-client's `mcp_protocol`.

/// basic#statelessness: "Servers MUST NOT rely on prior requests over the same
/// connection to establish context".
/// basic/versioning#backward-compatibility-with-initialization-based-versions:
/// `_meta` selects this behaviour and `initialize` the older one, and a server
/// may "serve both eras concurrently on the same [...] process".
#[tokio::test]
async fn requests_need_no_handshake() {
    let project = Project::new();
    let app = App::start("shop", "shop-1");
    let env = [("TAURI_CONNECTOR_PORT", app.port.to_string())];
    let mut mcp = Mcp::start(&project.dir, &env);
    for version in ["2025-11-25", "2025-03-26"] {
        mcp.stateless = true;
        // Works at any time, so it comes first in one round and later in the other.
        let result = mcp.call("bridge_status", json!({})).await;
        assert_eq!(result["resultType"], "complete", "{result}");
        assert!(result["structuredContent"].is_object());
        let discovered = &mcp.request("server/discover", json!({})).await["result"];
        assert_eq!(discovered["supportedVersions"][0], "2026-07-28");
        assert_eq!(
            discovered["capabilities"],
            json!({"tools": {"listChanged": false}})
        );
        let instructions = discovered["instructions"].as_str().unwrap();
        assert!(instructions.contains("appInstanceId"), "{instructions}");
        let served = &discovered["_meta"]["dev.tauri-connector/project"]["served"];
        assert_eq!(served["appName"], "shop");
        let list = &mcp.request("tools/list", json!({})).await["result"];
        let tools = list["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 47);
        assert!(tools.iter().all(|tool| tool["name"] != "driver_session"));
        assert!(list["ttlMs"].is_u64());
        let ping = mcp.request("ping", json!({})).await;
        assert_eq!(ping["error"]["code"], -32601);

        mcp.stateless = false;
        let result = mcp.initialize(version).await;
        assert_eq!(result["protocolVersion"], version);
        assert!(result.get("resultType").is_none(), "{result}");
        assert_eq!(mcp.request("ping", json!({})).await["result"], json!({}));
        let list = &mcp.request("tools/list", json!({})).await["result"];
        assert_eq!(list["tools"].as_array().unwrap().len(), 48);
        assert!(list.get("ttlMs").is_none());
        let result = mcp.call("bridge_status", json!({})).await;
        assert!(result.get("resultType").is_none(), "{result}");
        assert_eq!(
            result.get("structuredContent").is_some(),
            version == "2025-11-25"
        );
    }
}

/// basic#statelessness: "State that needs to span multiple requests [...] MUST
/// be referenced by an explicit identifier the client passes on each request."
#[tokio::test]
async fn requests_that_stand_alone_name_their_app() {
    let project = Project::new();
    let shop = App::start("shop", "shop-1");
    project.record(&shop);
    // Without a record here, so it is not this project's app.
    let bank = App::start("bank", "bank-1");
    let env = [("TAURI_CONNECTOR_PORT_RANGE", bank.port.to_string())];
    let mut mcp = Mcp::start(&project.dir, &env);
    let tool = "ipc_get_backend_state";
    let named = |id: &str| json!({ "appInstanceId": id });
    let devices = mcp.text("list_devices", json!({})).await;
    assert!(devices.contains("shop-1") && devices.contains("bank-1"));

    // Someone else's choice, on the same process.
    let start = json!({"action": "start", "port": bank.port});
    mcp.text("driver_session", start).await;
    for (args, received) in [
        (json!({}), (1, 0)),
        (named("bank-1"), (0, 1)),
        (json!({}), (1, 0)),
        (named("shop-1"), (1, 0)),
    ] {
        mcp.stateless = true;
        mcp.text(tool, args.clone()).await;
        assert_eq!(
            (shop.received().len(), bank.received().len()),
            received,
            "{args}"
        );
        mcp.stateless = false;
        mcp.text(tool, json!({})).await;
        assert_eq!((shop.received().len(), bank.received().len()), (0, 1));
    }

    mcp.stateless = true;
    for (tool, args, expected) in [
        (tool, named("shop-2"), "app_not_found"),
        (tool, json!({"appInstanceId": 7}), "invalid_arguments"),
        // Works without an app.
        ("list_devices", named("shop-1"), "invalid_arguments"),
        (
            "driver_session",
            json!({"action": "status"}),
            "unsupported_feature",
        ),
    ] {
        let (code, error) = mcp.failure(tool, args.clone()).await;
        assert_eq!(code, expected, "{tool} {args}: {error}");
        assert!(error.contains("appInstanceId"), "{error}");
    }

    // An instance does not come back, but the project's app does.
    let port = shop.port;
    shop.stop().await;
    let shop = App::on(listen_again(port).await, "shop", "shop-2");
    project.record(&shop);
    let (code, _) = mcp.failure(tool, named("shop-1")).await;
    assert_eq!(code, "app_not_found");
    assert_eq!(shop.received(), Vec::<Value>::new());
    mcp.text(tool, json!({})).await;
    mcp.text(tool, named("shop-2")).await;
    assert_eq!((shop.received().len(), bank.received().len()), (2, 0));
}

#[tokio::test]
async fn the_core_list_is_opt_in() {
    let project = Project::new();
    let env = [("TAURI_CONNECTOR_MCP_TOOLS", "core".to_string())];
    let mut mcp = Mcp::start(&project.dir, &env);
    let instructions = mcp.initialize("2025-11-25").await["instructions"].clone();
    assert!(instructions
        .as_str()
        .unwrap()
        .contains("TAURI_CONNECTOR_MCP_TOOLS"));
    let list = mcp.request("tools/list", json!({})).await;
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 18);
    assert!(tools.iter().any(|tool| tool["name"] == "driver_session"));
    // The others still answer when called by name.
    mcp.text("get_setup_instructions", json!({})).await;
}
