mod support;

use connector_client::discovery::{
    discover_instances, resolve_connection, select_unique, survey, validate_identity,
    ConnectionOptions, ConnectionSource, ConnectorInstance, ResolvedConnection,
};
use connector_client::identity::{same_app, AppIdentity};
use connector_client::ConnectorClient;
use futures_util::{future::join_all, StreamExt};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;
use support::{options, temp, write_record, FakeApp};

fn identity() -> AppIdentity {
    AppIdentity {
        app_instance_id: "one".into(),
        app_id: "fixture".into(),
        pid: 42,
        started_at: 123,
        inspection_protocol_version: 1,
        workflow_protocol_version: Some(1),
        ..AppIdentity::default()
    }
}
fn hint() -> ConnectorInstance {
    ConnectorInstance {
        pid: 42,
        ws_port: 9555,
        mcp_port: None,
        mcp_port_source: None,
        bridge_port: None,
        app_name: None,
        app_id: Some("fixture".into()),
        app_instance_id: Some("one".into()),
        log_dir: None,
        exe: None,
        started_at: Some(123),
        pid_file: PathBuf::from("fixture.connector.json"),
        project_name: None,
        project_root: None,
        cargo_package: None,
        startup_error: None,
    }
}
#[test]
fn explicit_identity_and_stale_pid_are_rejected() {
    assert!(validate_identity(&identity(), Some("fixture"), Some("one"), Some(&hint())).is_ok());
    assert!(validate_identity(&identity(), Some("other"), None, None).is_err());
    assert!(validate_identity(&identity(), None, Some("other"), None).is_err());
    let mut stale = hint();
    stale.started_at = Some(122);
    assert!(validate_identity(&identity(), None, None, Some(&stale)).is_err());
    stale = hint();
    stale.app_instance_id = Some("prior-process".into());
    assert!(validate_identity(&identity(), None, None, Some(&stale)).is_err());
    stale = hint();
    stale.pid = 43;
    assert!(validate_identity(&identity(), None, None, Some(&stale)).is_err());
}
#[test]
fn ambiguous_candidates_never_choose_recent_or_first() {
    let candidate = ResolvedConnection {
        host: "127.0.0.1".into(),
        port: 9555,
        source: ConnectionSource::PortScan,
        instance: None,
        identity: Some(identity()),
    };
    assert!(select_unique(vec![])
        .unwrap_err()
        .starts_with("app_not_found"));
    assert!(select_unique(vec![candidate.clone(), candidate.clone()])
        .unwrap_err()
        .starts_with("ambiguous_app"));
    assert_eq!(
        select_unique(vec![candidate])
            .unwrap()
            .identity
            .unwrap()
            .app_instance_id,
        "one"
    );
}
#[test]
fn explicit_missing_pid_file_cannot_search_nearby_files() {
    let root = std::env::temp_dir().join(format!(
        "connector-routing-{}",
        connector_client::inspection::new_request_key()
    ));
    std::fs::create_dir_all(root.join("target")).unwrap();
    std::fs::write(
        root.join("target/.connector.json"),
        serde_json::to_vec(&hint()).unwrap(),
    )
    .unwrap();
    assert!(discover_instances(&root, None, Some(&root.join("missing.json"))).is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

/// An app with tauri-plugin-connector 0.15: it answers `bridge_status`
/// without an inspection protocol and replies to any unknown command with id
/// `unknown`, so identity requests never settle; `ping` still answers `pong`.
async fn legacy_app() -> FakeApp {
    FakeApp::start(|request| {
        Some(match request["type"].as_str() {
            Some("ping") => json!({"result":"pong"}),
            Some("bridge_status") => json!({"result":{"running":true,"connected_windows":1}}),
            _ => json!({"id":"unknown","error":"Invalid request: unknown variant `inspection`"}),
        })
    })
    .await
}

fn legacy_pid_file(port: u16) -> (PathBuf, PathBuf) {
    let root = temp("legacy");
    let path = root.join(".connector.json");
    std::fs::write(
        &path,
        json!({"pid":std::process::id(),"ws_port":port,"app_id":"com.example.hub","started_at":1})
            .to_string(),
    )
    .unwrap();
    (root, path)
}

#[tokio::test]
async fn pid_file_routing_to_a_pre_identity_plugin_says_upgrade_not_app_not_found() {
    let app = legacy_app().await;
    let port = app.port;
    let (root, path) = legacy_pid_file(port);

    let mut by_pid_file = options(&root);
    by_pid_file.pid_file = Some(path.clone());
    let error = resolve_connection(by_pid_file).await.unwrap_err();
    assert!(error.starts_with("capability_unavailable"), "{error}");
    assert!(error.contains("older than 0.16.0"), "{error}");
    assert!(error.contains(&format!("--port {port}")), "{error}");

    let mut by_app_id = options(&root);
    by_app_id.app_id = Some("com.example.hub".into());
    by_app_id.pid_file = Some(path.clone());
    let error = resolve_connection(by_app_id).await.unwrap_err();
    assert!(error.contains("older than 0.16.0"), "{error}");

    // An explicit port plus an identity constraint still refuses to connect
    // unverified, but names the real cause.
    let mut explicit = options(&root);
    explicit.port = Some(port);
    explicit.app_id = Some("com.example.hub".into());
    let error = resolve_connection(explicit).await.unwrap_err();
    assert!(error.contains("older than 0.16.0"), "{error}");

    // `status` reports the instance as alive with an old plugin, not stale.
    let mut by_pid_file = options(&root);
    by_pid_file.pid_file = Some(path);
    let rows = survey(by_pid_file).await.instances;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state(), "legacy_plugin");
    assert!(rows[0].pid_alive && rows[0].ws_reachable);

    // A bare --port keeps connecting without identity verification.
    let mut bare = options(&root);
    bare.port = Some(port);
    let resolved = resolve_connection(bare).await.unwrap();
    assert_eq!(resolved.port, port);
    assert!(resolved.identity.is_none());
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn an_app_that_runs_but_does_not_answer_is_neither_stale_nor_too_old() {
    // The system still takes connections for an app that is paused.
    let paused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let paused_port = paused.local_addr().unwrap().port();
    // This one got as far as opening the WebSocket.
    let mute = FakeApp::start(|_| None).await;
    let mut ports = vec![paused_port, mute.port];
    // At some point too many wait. Windows then refuses more.
    let full = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    if cfg!(unix) {
        let address = full.local_addr().unwrap();
        let wait = Duration::from_millis(200);
        while std::net::TcpStream::connect_timeout(&address, wait).is_ok() {}
        ports.push(address.port());
    }
    // Asked for by its port, it could be any app.
    let mut by_port = options(Path::new("/"));
    by_port.port = Some(paused_port);
    let by_record = join_all(ports.into_iter().map(|port| async move {
        let root = temp("busy");
        let record = root.join("target/.connector.json");
        // Its process is this one, which runs.
        write_record(&record, port, &nearby(&root));
        let mut by_pid_file = options(&root);
        by_pid_file.pid_file = Some(record.clone());
        for found in join_all([options(&root), by_pid_file].map(survey)).await {
            let error = found.resolved.unwrap_err();
            let pid = std::process::id();
            let app = format!("Fake (com.example.nearby) pid {pid} on port {port}");
            assert!(
                error.starts_with(&format!("connection_failed: {app}: the app runs")),
                "{error}"
            );
            assert!(error.ends_with("Try again"), "{error}");
            let mut rows = found.instances.iter();
            let row = rows.find(|row| row.instance.pid_file == record).unwrap();
            assert_eq!((row.state(), row.stale), ("unresponsive", false));
        }
        std::fs::remove_dir_all(root).unwrap();
    }));
    let (by_port, _) = tokio::join!(resolve_connection(by_port), by_record);
    let error = by_port.unwrap_err();
    let start =
        format!("WebSocket connection failed: no answer from 127.0.0.1:{paused_port} within 1.5 s");
    assert!(error.starts_with(&start), "{error}");
    assert!(error.ends_with("Try again"), "{error}");

    // A port that refuses, or whose server hangs up, is not the app's any more.
    drop(paused);
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hangs_up = server.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = server.accept().await {
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            socket.next().await;
        }
    });
    let root = temp("not-busy");
    for port in [paused_port, hangs_up] {
        write_record(&root.join("target/.connector.json"), port, &nearby(&root));
        let error = resolve_connection(options(&root)).await.unwrap_err();
        assert!(error.starts_with("stale_pid_file"), "{error}");
    }
    std::fs::remove_dir_all(root).unwrap();
}

fn nearby(workspace: &Path) -> Value {
    support::identity("nearby-instance", "com.example.nearby", workspace)
}

#[tokio::test]
async fn a_live_pid_file_below_the_working_directory_routes_every_command() {
    // R2 regression: the app runs with cwd `src-tauri`, so its workspace does
    // not contain the repo root. `status` listed it as ready while `windows`
    // and `runtime-health` failed with app_not_found from the repo root.
    let root = temp("nearby");
    let app_dir = root.join("src-tauri");
    let record = app_dir.join("target/.connector.json");
    let who = nearby(&app_dir);
    let app = FakeApp::with_identity(who.clone()).await;
    write_record(&record, app.port, &who);
    let resolved = resolve_connection(options(&root)).await.unwrap();
    assert_eq!(resolved.port, app.port);
    assert!(matches!(resolved.source, ConnectionSource::PidFile));
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn the_app_that_answers_on_a_recorded_port_counts_not_the_record() {
    let root = temp("outdated");
    let record = root.join("target/.connector.json");
    let app = FakeApp::with_identity(nearby(Path::new("/"))).await;

    // The same app, restarted: `status` and every other command use it.
    let mut before = nearby(Path::new("/"));
    before["appInstanceId"] = json!("previous-run");
    write_record(&record, app.port, &before);
    let found = survey(options(&root)).await;
    let resolved = found.resolved.unwrap();
    assert_eq!(resolved.port, app.port);
    assert!(resolved.instance.is_none(), "the record is not its own");
    let row = |state: &str| {
        let mut rows = found.instances.iter();
        rows.find(|row| row.instance.ws_port == app.port && row.state() == state)
    };
    assert_eq!(row("stale").unwrap().instance.pid_file, record);
    assert!(row("ready").is_some());
    let resolved = resolve_connection(options(&root)).await.unwrap();
    assert_eq!(resolved.port, app.port);

    // Another app that took over the port is named, not used.
    before["appId"] = json!("com.example.gone-for-test");
    write_record(&record, app.port, &before);
    let error = resolve_connection(options(&root)).await.unwrap_err();
    assert!(error.starts_with("stale_pid_file"), "{error}");
    let port = app.port;
    assert!(
        error.contains(&format!("port {port} now answers as com.example.nearby")),
        "{error}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_restarted_app_is_followed_only_by_binding_a_new_client() {
    let root = temp("restart");
    let record = root.join("target/.connector.json");
    let run = |instance: &str, app_id: &str| support::identity(instance, app_id, &root);
    let first = FakeApp::with_identity(run("run-1", "com.example.r2")).await;
    write_record(&record, first.port, &run("run-1", "com.example.r2"));
    let before = resolve_connection(options(&root)).await.unwrap();
    let mut client = ConnectorClient::new();
    let identity = before.identity.unwrap();
    client.bind_instance(&identity.app_instance_id).unwrap();
    client.connect(&before.host, before.port).await.unwrap();

    // It restarts on another port, as a new instance.
    drop(first);
    let second = FakeApp::with_identity(run("run-2", "com.example.r2")).await;
    write_record(&record, second.port, &run("run-2", "com.example.r2"));
    assert!(client.connect(&before.host, before.port).await.is_err());
    let after = resolve_connection(options(&root)).await.unwrap();
    assert_eq!(after.port, second.port);
    let restarted = after.identity.unwrap();
    assert!(same_app(&identity, &restarted));

    // The bound client never switches by itself.
    let refused = client.connect(&after.host, after.port).await.unwrap_err();
    assert!(refused.starts_with("app_identity_mismatch"), "{refused}");
    assert!(!client.is_connected());
    assert!(client.bind_instance(&restarted.app_instance_id).is_err());
    let mut client = ConnectorClient::new();
    client.bind_instance(&restarted.app_instance_id).unwrap();
    client.connect(&after.host, after.port).await.unwrap();

    // Whatever else takes its place is another app.
    drop(second);
    let other = FakeApp::with_identity(run("run-3", "com.example.gfit")).await;
    write_record(&record, other.port, &run("run-3", "com.example.gfit"));
    let found = resolve_connection(options(&root)).await.unwrap();
    assert!(!same_app(&restarted, &found.identity.unwrap()));
    let refused = client.connect(&found.host, found.port).await.unwrap_err();
    assert!(refused.starts_with("app_identity_mismatch"), "{refused}");
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn another_app_of_the_same_workspace_is_not_the_app_restarted() {
    // Started as `target/debug/<app>`, both report the Cargo workspace as
    // their project.
    let root = temp("workspace");
    std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
    let start = |name: &'static str| {
        let mut who = support::identity(name, &format!("com.example.{name}"), &root);
        who["projectRoot"] = json!(root);
        let record = root.join(format!("target/.connector-{name}.json"));
        async move {
            let app = FakeApp::with_identity(who.clone()).await;
            write_record(&record, app.port, &who);
            app
        }
    };
    let (shop, bank) = (start("shop").await, start("bank").await);
    let find = |app_id: Option<&str>| {
        let app_id = app_id.map(str::to_owned);
        resolve_connection(ConnectionOptions {
            app_id,
            ..options(&root)
        })
    };
    assert!(find(None).await.unwrap_err().starts_with("ambiguous_app"));
    let before = find(Some("com.example.shop")).await.unwrap();
    assert_eq!(before.port, shop.port);

    // Whoever worked with the shop must not go on with the bank.
    drop(shop);
    let left = find(None).await.unwrap();
    assert_eq!(left.port, bank.port);
    let (before, left) = (before.identity.unwrap(), left.identity.unwrap());
    assert_eq!(before.project_root, left.project_root);
    assert!(!same_app(&before, &left));
    std::fs::remove_dir_all(root).unwrap();
}

fn exited_pid() -> u32 {
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--list")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    child.wait().unwrap();
    child.id()
}

fn scanned(app_id: &str, port: u16) -> ResolvedConnection {
    let mut identity = identity();
    identity.app_id = app_id.into();
    identity.app_name = Some("GFIT Workout".into());
    ResolvedConnection {
        host: "127.0.0.1".into(),
        port,
        source: ConnectionSource::PortScan,
        instance: None,
        identity: Some(identity),
    }
}

fn stale_record() -> connector_client::discovery::StaleRecord {
    let mut instance = hint();
    instance.app_name = Some("R2".into());
    instance.app_id = Some("com.example.r2".into());
    instance.ws_port = 9560;
    connector_client::discovery::StaleRecord {
        instance,
        reason: "process 42 is not running".into(),
    }
}

#[test]
fn a_stale_pid_file_refuses_an_unrelated_port_scanned_app() {
    use connector_client::discovery::stale_record_gate;
    // R2 regression: a dead R2 record must not hand the session to GFIT
    // Workout listening on 9555.
    let error = stale_record_gate(
        &[stale_record()],
        &[scanned("com.gfit.workout", 9555)],
        false,
    )
    .unwrap_err();
    assert!(error.starts_with("stale_pid_file"), "{error}");
    assert!(error.contains("fixture.connector.json"), "{error}");
    assert!(error.contains("R2 (com.example.r2)"), "{error}");
    assert!(
        error.contains("GFIT Workout (com.gfit.workout) pid 42 on port 9555"),
        "{error}"
    );
    assert!(error.contains("--app-id com.gfit.workout"), "{error}");
    assert!(error.contains("TAURI_CONNECTOR_ANY_APP=1"), "{error}");

    // Nothing found at all still names the stale record.
    let error = stale_record_gate(&[stale_record()], &[], false).unwrap_err();
    assert!(
        error.contains("no running app with that identity"),
        "{error}"
    );
}

#[test]
fn a_stale_pid_file_allows_its_own_app_or_an_explicit_opt_in() {
    use connector_client::discovery::stale_record_gate;
    let others = [
        scanned("com.gfit.workout", 9555),
        scanned("com.example.r2", 9561),
    ];
    let same = stale_record_gate(&[stale_record()], &others, false)
        .unwrap()
        .unwrap();
    assert_eq!(same.len(), 1);
    assert_eq!(same[0].port, 9561);
    // Opt-in and "no stale record" leave the existing selection untouched.
    assert!(stale_record_gate(&[stale_record()], &others[..1], true)
        .unwrap()
        .is_none());
    assert!(stale_record_gate(&[], &others[..1], false)
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn resolve_names_a_dead_pid_file_instead_of_attaching_elsewhere() {
    let root = temp("dead");
    let pid = exited_pid();
    let mut gone = support::identity("gone", "com.example.gone-for-test", &root);
    gone["pid"] = json!(pid);
    write_record(&root.join("target/.connector.json"), 9599, &gone);
    // Whatever else runs on this machine's scan range, it is not this app.
    let error = resolve_connection(options(&root)).await.unwrap_err();
    assert!(error.starts_with("stale_pid_file"), "{error}");
    assert!(
        error.contains("Fake (com.example.gone-for-test)"),
        "{error}"
    );
    assert!(
        error.contains(&format!("process {pid} is not running")),
        "{error}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn status_rows_carry_the_reported_plugin_version() {
    use connector_client::discovery::plugin_version_label;
    let root = temp("version");
    let app = FakeApp::with_identity(nearby(&root)).await;
    let mut by_pid_file = options(&root);
    by_pid_file.pid_file = Some(root.join("target/.connector.json"));
    write_record(
        &root.join("target/.connector.json"),
        app.port,
        &nearby(&root),
    );
    let rows = survey(by_pid_file).await.instances;
    let identity = rows[0].identity.as_ref().unwrap();
    assert_eq!(identity.plugin_version.as_deref(), Some("0.17.5-test"));
    assert_eq!(identity.app_name.as_deref(), Some("Fake"));
    assert_eq!(plugin_version_label(Some(identity)), "0.17.5-test");
    // An older plugin answers without the field.
    let old = AppIdentity::parse(json!({"appInstanceId":"a","appId":"b",
        "pid":1,"startedAt":1,"inspectionProtocolVersion":1}))
    .unwrap();
    assert!(old.plugin_version.is_none());
    assert_eq!(plugin_version_label(Some(&old)), "<0.17.5 (unreported)");
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_connector_that_failed_to_start_is_reported_not_attached_through_its_port() {
    // Exact port taken: the app runs, but the port in its PID file belongs to
    // another app. Status says `failed`; commands name the failure instead of
    // attaching to the other app.
    let root = temp("failed");
    let other = FakeApp::with_identity(nearby(&root)).await;
    let port = other.port;
    let record = root.join("target/.connector.json");
    std::fs::create_dir_all(root.join("target")).unwrap();
    std::fs::write(
        &record,
        json!({"pid":std::process::id(),"ws_port":port,
            "app_name":"Pinned","app_id":"com.example.pinned","started_at":1,
            "startup_error":format!("WebSocket server: port {port} is in use")})
        .to_string(),
    )
    .unwrap();
    let found = survey(options(&root)).await;
    let mut rows = found.instances.iter();
    let row = rows.find(|row| row.instance.pid_file == record).unwrap();
    assert_eq!((row.state(), row.ws_reachable), ("failed", false));
    let reason = row.error.as_deref().unwrap();
    assert!(reason.contains("is in use"), "{reason}");
    let error = found.resolved.unwrap_err();
    assert!(error.contains("connector did not start"), "{error}");
    assert!(error.contains("Pinned (com.example.pinned)"), "{error}");
    std::fs::remove_dir_all(root).unwrap();
}
