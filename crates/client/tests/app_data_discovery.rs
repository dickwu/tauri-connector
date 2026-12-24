//! Discovery beyond the records near the working directory: the records of
//! packaged apps in their app data directory, the port scan, and the
//! environment variables that steer both.
//!
//! Own test binary: it sets process-wide environment variables.
mod support;

use connector_client::discovery::{
    app_data_pid_files, endpoint_identity, instance_statuses, is_unauthorized_error,
    port_scan_status, resolve_connection, scan_statuses, survey, ConnectionOptions,
    ConnectionSource, InstanceStatus, APP_DATA_ROOT_ENV,
};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use support::{identity, options, temp, write_record, FakeApp};
use tokio::sync::{Mutex, MutexGuard};

const RANGE: &str = "TAURI_CONNECTOR_PORT_RANGE";

/// The environment of one test, which no other test changes meanwhile. The
/// real app data directory and the real port range stay out of the picture:
/// nothing listens on port 1.
struct Env {
    data_root: PathBuf,
    _lock: MutexGuard<'static, ()>,
}

impl Env {
    async fn new() -> Self {
        static LOCK: Mutex<()> = Mutex::const_new(());
        let lock = LOCK.lock().await;
        let data_root = temp("app-data");
        std::env::set_var(APP_DATA_ROOT_ENV, &data_root);
        std::env::set_var(RANGE, "1-1");
        Self {
            data_root,
            _lock: lock,
        }
    }

    /// Where a packaged app leaves its record.
    fn record(&self, app_id: &str) -> PathBuf {
        self.data_root
            .join(app_id)
            .join(".tauri-connector/.connector.json")
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.data_root);
    }
}

/// A packaged app launched with `open` runs from `/` with its executable
/// outside any `target/` directory, so it writes its PID file to its app data
/// dir. Discovery must find it there from any working directory, and an app
/// that refuses identity must not be reported as "nothing running".
#[tokio::test]
async fn a_bundle_outside_target_is_found_through_its_app_data_pid_file() {
    let env = Env::new().await;
    let cwd = temp("elsewhere");

    let bundle = identity("bundle-instance", "com.example.bundle", Path::new("/"));
    let app = FakeApp::with_identity(bundle.clone()).await;
    let record = env.record("com.example.bundle");
    write_record(&record, app.port, &bundle);
    // An exited app's record is ignored, not reported as stale.
    let mut closed = identity("closed", "com.example.closed", Path::new("/"));
    closed["pid"] = json!(u32::MAX - 1);
    write_record(&env.record("com.example.closed"), 1, &closed);
    assert_eq!(app_data_pid_files(&env.data_root).len(), 2);

    let resolved = resolve_connection(options(&cwd)).await.unwrap();
    assert_eq!(resolved.port, app.port);
    assert!(matches!(resolved.source, ConnectionSource::PidFile));
    assert_eq!(resolved.instance.unwrap().pid_file, record);

    let found = survey(options(&cwd)).await;
    assert_eq!(found.resolved.unwrap().port, app.port);
    assert_eq!(found.instances.len(), 1, "{:?}", found.instances);
    assert_eq!(found.instances[0].state(), "ready");

    // Before 0.17.8 an app that needs a workflow token was skipped silently
    // and the CLI said app_not_found; now it names the port and the token.
    std::fs::remove_file(&record).unwrap();
    let locked = FakeApp::start(|_| {
        Some(json!({"error":
            r#"{"code":"unauthorized","message":"Workflow credential is missing or invalid"}"#}))
    })
    .await;
    std::env::set_var(RANGE, locked.port.to_string());
    let found = survey(options(&cwd)).await;
    let error = found.resolved.unwrap_err();
    assert!(error.starts_with("unauthorized"), "{error}");
    assert!(error.contains(&locked.port.to_string()), "{error}");
    assert!(error.contains("TAURI_CONNECTOR_WORKFLOW_TOKEN"), "{error}");
    assert_eq!(found.instances.len(), 1);
    assert_eq!(found.instances[0].state(), "unauthorized");

    // Nothing at all: the error lists where discovery looked.
    std::env::set_var(RANGE, "1-1");
    let error = resolve_connection(options(&cwd)).await.unwrap_err();
    assert!(error.starts_with("app_not_found"), "{error}");
    assert!(
        error.contains(&env.data_root.display().to_string()),
        "{error}"
    );
    assert!(error.contains("ports 1-1"), "{error}");
    std::fs::remove_dir_all(cwd).unwrap();
}

#[tokio::test]
async fn empty_variables_count_as_unset() {
    const VARIABLES: [&str; 7] = [
        "TAURI_CONNECTOR_HOST",
        "TAURI_CONNECTOR_PORT",
        "TAURI_CONNECTOR_APP_ID",
        "TAURI_CONNECTOR_APP_INSTANCE_ID",
        "TAURI_CONNECTOR_PROJECT",
        "TAURI_CONNECTOR_PID_FILE",
        "TAURI_CONNECTOR_WORKFLOW_TOKEN",
    ];
    let _env = Env::new().await;
    let cwd = temp("empty-variables");
    let who = identity("one", "com.example.one", &cwd);
    // An empty token is a wrong one.
    let app = FakeApp::start(move |request| {
        Some(match request["args"].get("authToken") {
            None => json!({"result": who}),
            Some(_) => json!({"error": r#"{"code":"unauthorized","message":"wrong token"}"#}),
        })
    })
    .await;
    std::env::set_var(RANGE, app.port.to_string());
    for name in VARIABLES {
        std::env::set_var(name, "");
    }
    let resolved = resolve_connection(options(&cwd)).await;
    for name in VARIABLES {
        std::env::remove_var(name);
    }
    assert_eq!(resolved.map(|found| found.port), Ok(app.port));
    std::fs::remove_dir_all(cwd).unwrap();
}

#[tokio::test]
async fn a_host_without_a_port_is_searched_for_the_app() {
    let _env = Env::new().await;
    let cwd = temp("host-only");
    let app = FakeApp::with_identity(identity("one", "com.example.one", &cwd)).await;
    std::env::set_var(RANGE, app.port.to_string());
    let by_host = ConnectionOptions {
        host: Some("127.0.0.1".into()),
        ..options(&cwd)
    };
    assert_eq!(
        resolve_connection(by_host).await.map(|found| found.port),
        Ok(app.port)
    );
    std::fs::remove_dir_all(cwd).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_silent_port_of_another_machine_gets_more_time_and_is_no_recorded_app() {
    let _env = Env::new().await;
    let (cwd, recorded) = (temp("slow-host"), temp("slow-host-record"));
    // Accepts connections and says nothing.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = silent.local_addr().unwrap().port();
    std::env::set_var(RANGE, port.to_string());
    let here = identity("here", "com.example.here", &recorded);
    write_record(&recorded.join("target/.connector.json"), port, &here);
    let find = |cwd: PathBuf| async move {
        let by_host = ConnectionOptions {
            // This machine, but only the system's resolver knows that.
            host: Some("127.1".into()),
            ..options(&cwd)
        };
        let started = Instant::now();
        let error = resolve_connection(by_host).await.unwrap_err();
        assert!(error.starts_with("app_not_found"), "{error}");
        std::fs::remove_dir_all(cwd).unwrap();
        started.elapsed()
    };
    let (waited, _) = tokio::join!(find(cwd), find(recorded));
    assert!(waited > Duration::from_secs(1), "{waited:?}");
}

#[tokio::test]
async fn the_port_range_is_searched_once_and_only_when_it_can_matter() {
    let _env = Env::new().await;
    let project = temp("no-scan");
    std::fs::create_dir_all(project.join("src-tauri")).unwrap();
    std::fs::write(project.join("src-tauri/Cargo.toml"), "[package]\n").unwrap();
    let record = project.join("src-tauri/target/.connector.json");
    let mut own = identity("own", "com.example.own", Path::new("/"));
    own["projectRoot"] = json!(project);
    own["logDir"] = json!(project.join("logs"));
    let app = FakeApp::with_identity(own.clone()).await;
    write_record(&record, app.port, &own);
    // The only port in the range belongs to somebody else.
    let other =
        FakeApp::with_identity(identity("other", "com.example.other", Path::new("/"))).await;
    std::env::set_var(RANGE, other.port.to_string());

    let resolved = resolve_connection(options(&project)).await.unwrap();
    assert_eq!(resolved.port, app.port);
    assert_eq!(
        resolved.identity.unwrap().log_dir,
        Some(project.join("logs"))
    );
    assert_eq!((app.connections(), other.connections()), (1, 0));

    // `status` lists every app, and still asks each port once.
    let found = survey(options(&project)).await;
    assert_eq!(found.resolved.unwrap().port, app.port);
    let ports: Vec<u16> = found.instances.iter().map(|i| i.instance.ws_port).collect();
    assert_eq!(ports, [app.port, other.port]);
    assert_eq!((app.connections(), other.connections()), (2, 1));

    // Up to 0.17.12 a second instance replaced the record of the first, so
    // the record of such a plugin does not rule out another instance.
    own.as_object_mut().unwrap().remove("logDir");
    let older = FakeApp::with_identity(own.clone()).await;
    write_record(&record, older.port, &own);
    let resolved = resolve_connection(options(&project)).await.unwrap();
    assert_eq!((resolved.port, other.connections()), (older.port, 2));
    std::fs::remove_dir_all(project).unwrap();
}

#[tokio::test]
async fn records_of_unresponsive_apps_are_asked_at_the_same_time() {
    let env = Env::new().await;
    let cwd = temp("unresponsive");
    // Each accepts connections and then says nothing.
    let mut silent = Vec::new();
    for n in 0..4 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let app_id = format!("com.example.silent{n}");
        let port = listener.local_addr().unwrap().port();
        let who = identity("silent", &app_id, Path::new("/"));
        write_record(&env.record(&app_id), port, &who);
        silent.push(listener);
    }
    let started = Instant::now();
    let found = survey(options(&cwd)).await;
    let elapsed = started.elapsed();
    assert_eq!(found.instances.len(), 4);
    let mut states = found.instances.iter().map(InstanceStatus::state);
    assert!(states.all(|state| state == "unresponsive"));
    // One after the other they take 1.5 s each.
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    std::fs::remove_dir_all(cwd).unwrap();
}

/// What `status` of the released 0.17 CLI does. Cargo can build that CLI with
/// this version of the client.
async fn released_status(options: &ConnectionOptions, host: &str) -> Vec<InstanceStatus> {
    let mut rows = instance_statuses(&options.cwd, None, None, Some(host)).await;
    let resolved = resolve_connection(options.clone()).await.ok();
    rows.extend(resolved.and_then(|app| port_scan_status(&app, &rows)));
    let others = scan_statuses(host, &rows).await;
    rows.extend(others);
    rows
}

#[tokio::test]
async fn the_released_status_command_lists_every_app_once() {
    let _env = Env::new().await;
    let cwd = temp("released-status");
    let own = identity("own", "com.example.own", &cwd);
    let app = FakeApp::with_identity(own.clone()).await;
    write_record(&cwd.join("target/.connector.json"), app.port, &own);
    let scanned =
        FakeApp::with_identity(identity("other", "com.example.other", Path::new("/"))).await;
    std::env::set_var(RANGE, scanned.port.to_string());
    // Outside the range, so that only `--port` leads to it.
    let named = FakeApp::with_identity(identity("far", "com.example.far", Path::new("/"))).await;
    // Both have the port of an app that is gone.
    for (pid, port) in [(u32::MAX - 1, scanned.port), (u32::MAX - 2, named.port)] {
        let mut gone = identity("gone", "com.example.gone", &cwd);
        gone["pid"] = json!(pid);
        let record = cwd.join(format!("target/.connector-{pid}.json"));
        write_record(&record, port, &gone);
    }

    // An empty `TAURI_CONNECTOR_HOST` reaches the client as an empty host.
    for (host, port) in [
        ("127.0.0.1", None),
        ("127.0.0.1", Some(named.port)),
        ("", None),
    ] {
        let options = ConnectionOptions {
            port,
            ..options(&cwd)
        };
        let mut rows = released_status(&options, host).await;
        let mut expected = survey(options).await.instances;
        let key = |row: &InstanceStatus| (row.instance.ws_port, row.state());
        rows.sort_by_key(key);
        expected.sort_by_key(key);
        assert_eq!(json!(rows), json!(expected));
        let mut states = vec![
            (app.port, "ready"),
            (scanned.port, "ready"),
            (scanned.port, "stale"),
            (named.port, "stale"),
        ];
        states.extend(port.map(|port| (port, "ready")));
        states.sort_unstable();
        assert_eq!(rows.iter().map(key).collect::<Vec<_>>(), states);
    }
    std::fs::remove_dir_all(cwd).unwrap();
}

#[tokio::test]
async fn functions_only_the_released_crates_call_keep_their_arguments() {
    let _env = Env::new().await;
    let cwd = temp("released-arguments");
    let own = identity("own", "com.example.own", &cwd);
    let app = FakeApp::with_identity(own.clone()).await;
    std::env::set_var(RANGE, app.port.to_string());
    write_record(&cwd.join("target/.connector.json"), app.port, &own);
    let mut gone = identity("gone", "com.example.gone", &cwd);
    gone["pid"] = json!(u32::MAX - 1);
    let left_behind = cwd.join("target/.connector-4294967294.json");
    write_record(&left_behind, 1, &gone);

    // The fake app does not listen on the second address. macOS does not have
    // it, so there a connection stays pending instead of being refused.
    let (here, elsewhere) = ("127.0.0.1", "127.0.0.2");
    for (app_id, pid_file, host, expected) in [
        (None, None, here, vec![false, true]),
        (None, None, elsewhere, vec![false, false]),
        (Some("com.example.own"), None, here, vec![true]),
        (None, Some(left_behind.as_path()), here, vec![false]),
    ] {
        let rows = instance_statuses(&cwd, app_id, pid_file, Some(host)).await;
        let mut ready: Vec<_> = rows.iter().map(|row| row.state() == "ready").collect();
        ready.sort_unstable();
        assert_eq!(ready, expected, "{app_id:?} {pid_file:?} {host}");
    }
    let listed = instance_statuses(&cwd, None, None, Some(here)).await;
    for (rows, host, added) in [(&[][..], here, 1), (&listed, here, 0), (&[], elsewhere, 0)] {
        assert_eq!(scan_statuses(host, rows).await.len(), added, "{host}");
    }

    let answer = endpoint_identity(here, app.port, 1_000).await;
    assert_eq!(answer.unwrap().app_id, "com.example.own");
    assert!(endpoint_identity(here, 1, 1_000).await.is_err());
    for (error, unauthorized) in [
        ("unauthorized: wrong token", true),
        (r#"{"code":"unauthorized","message":"wrong token"}"#, true),
        ("app_not_found: none answered", false),
    ] {
        assert_eq!(is_unauthorized_error(error), unauthorized, "{error}");
    }
    std::fs::remove_dir_all(cwd).unwrap();
}
