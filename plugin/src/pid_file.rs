//! The discovery record a running app leaves for the CLI and standalone MCP
//! (read back by `connector_client::discovery`): `.connector.json`, or
//! `.connector-<pid>.json` while another running instance has that one.

use std::io;
use std::path::{Path, PathBuf};

use connector_client::discovery::{RECORD_FILE, pid_is_alive};
use serde_json::{Value, json};

/// Directory for the record: the nearest `target` ancestor of the executable
/// (covers `target/debug`, `target/<triple>/release` and `.app` bundles built
/// under `target/`), otherwise `fallback` (in the app data directory), so the
/// file never lands inside an app bundle or next to an installed binary.
fn pid_file_dir(exe: &Path, fallback: &Path) -> PathBuf {
    exe.ancestors()
        .skip(1)
        .find(|dir| dir.file_name().is_some_and(|name| name == "target"))
        .unwrap_or(fallback)
        .to_path_buf()
}

/// The record of a process while another instance has [`RECORD_FILE`].
fn own_name(pid: impl std::fmt::Display) -> String {
    format!(".connector-{pid}.json")
}

/// Remove the record that this process wrote to `path`. An instance that
/// started at the same time can have moved it to its own name and taken
/// `path` (see [`write_record`]), so only a record of this process goes.
pub(crate) fn remove_own_pid_file(path: &Path, pid: u32) {
    for path in [path, &path.with_file_name(own_name(pid))] {
        let owned = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .is_some_and(|record| record["pid"] == pid);
        if owned {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// What a PID file says about the connector's endpoints.
pub(crate) struct PidFacts<'a> {
    pub(crate) ws_port: u16,
    pub(crate) mcp_port: Option<u16>,
    pub(crate) mcp_port_source: Option<&'a str>,
    pub(crate) bridge_port: u16,
    /// Set when the connector did not start; `ws_port` is then the port it
    /// was asked for (0 for a range).
    pub(crate) startup_error: Option<&'a str>,
}

/// Whether `record` describes another instance whose connector runs, so that
/// `own` must leave it alone.
fn is_in_use(record: &Value, own: &Value, alive: impl Fn(u32) -> bool) -> bool {
    let started = |info: &Value| info["startup_error"].is_null();
    let Some(pid) = record["pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
    else {
        return false;
    };
    // Process ids are reused; a port has one connector at a time.
    let port_is_ours = started(own) && record["ws_port"] == own["ws_port"];
    own["pid"] != pid && started(record) && !port_is_ours && alive(pid)
}

/// Remove the records that killed instances left in `dir`. The process id is
/// part of their name.
fn remove_dead_records(dir: &Path, alive: impl Fn(u32) -> bool) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let dead = name
            .to_str()
            .and_then(|name| name.strip_prefix(".connector-")?.split_once('.'))
            .filter(|(_, kind)| matches!(*kind, "json" | "json.tmp"))
            .and_then(|(pid, _)| pid.parse().ok())
            .is_some_and(|pid| !alive(pid));
        if dead {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Write `info`, the record of process `info.pid`, to `dir` and return its
/// path. The first running instance gets the name `.connector.json`, which is
/// the only one that CLIs up to 0.17.12 read.
fn write_record(dir: &Path, mut info: Value, alive: impl Fn(u32) -> bool) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    remove_dead_records(dir, &alive);
    let first = dir.join(RECORD_FILE);
    let name_of = |record: &Value| dir.join(own_name(&record["pid"]));
    let own = name_of(&info);
    // Moved into place when complete, so that nobody reads half a record.
    let unfinished = own.with_extension("json.tmp");
    let read = |path: &Path| {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        serde_json::from_str(&text).unwrap_or(Value::Null)
    };
    let prepare = |info: &mut Value, path: &Path| {
        info["pid_file"] = json!(path.to_string_lossy());
        std::fs::write(&unfinished, serde_json::to_string_pretty(info)?)
    };

    if !is_in_use(&read(&first), &info, &alive) {
        if std::fs::rename(&first, &unfinished).is_ok() {
            // Another instance can have taken the name since it was read.
            // This one takes it over and leaves the other its record.
            let moved = read(&unfinished);
            if is_in_use(&moved, &info, &alive) {
                let _ = std::fs::rename(&unfinished, name_of(&moved));
            }
        }
        prepare(&mut info, &first)?;
        // Of several instances that start at once, only one can link a name
        // that is free; renaming would replace the record of another.
        match std::fs::hard_link(&unfinished, &first) {
            Ok(()) => {
                let _ = std::fs::remove_file(&unfinished);
                return Ok(first);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => {
                // This file system has no links.
                std::fs::rename(&unfinished, &first)?;
                return Ok(first);
            }
        }
    }
    prepare(&mut info, &own)?;
    std::fs::rename(&unfinished, &own)?;
    Ok(own)
}

/// Leave the record of this instance so that the CLI finds its ports, next to
/// the build it runs from or else in `base_dir`. `log_dir` is the instance's
/// own directory. Returns the path for cleanup on exit.
pub(crate) fn write_instance_file(
    facts: PidFacts<'_>,
    app_name: &str,
    app_id: &str,
    project: &crate::project::Project,
    base_dir: &Path,
    log_dir: &Path,
) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let mut info = json!({
        "pid": std::process::id(),
        "ws_port": facts.ws_port,
        "mcp_port": facts.mcp_port,
        "bridge_port": facts.bridge_port,
        "app_name": app_name,
        "app_id": app_id,
        "app_instance_id": crate::identity::app_instance_id(),
        "project_name": project.name,
        "project_root": project.root.as_ref().map(|root| root.to_string_lossy().into_owned()),
        "cargo_package": project.cargo_package,
        "log_dir": log_dir.to_string_lossy(),
        "exe": exe.to_string_lossy(),
        "started_at": crate::identity::started_at(),
    });
    if let Some(source) = facts.mcp_port_source {
        info["mcp_port_source"] = json!(source);
    }
    if let Some(error) = facts.startup_error {
        info["startup_error"] = json!(error);
    }
    match write_record(&pid_file_dir(&exe, base_dir), info, pid_is_alive) {
        Ok(path) => {
            println!("[connector] PID file: {}", path.display());
            Some(path)
        }
        Err(e) => {
            eprintln!("[connector] Failed to write PID file: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use connector_client::discovery::{discover_instances, record_files};

    /// A directory whose `target/` holds the records under test.
    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            let id = uuid::Uuid::new_v4();
            Self(std::env::temp_dir().join(format!("connector-records-{id}")))
        }

        fn target(&self) -> PathBuf {
            self.0.join("target")
        }

        /// The process ids that discovery finds, first record first.
        fn found(&self) -> Vec<u32> {
            let records = discover_instances(&self.0, None, None);
            records.iter().map(|record| record.pid).collect()
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn started(pid: u32, ws_port: u16) -> Value {
        json!({"pid": pid, "ws_port": ws_port})
    }

    #[test]
    fn pid_file_goes_to_the_nearest_target_dir() {
        let fallback = Path::new("/data/logs");
        for (exe, expected) in [
            ("/p/src-tauri/target/debug/app", "/p/src-tauri/target"),
            ("/p/target/aarch64-apple-darwin/release/app", "/p/target"),
            (
                "/p/target/release/bundle/macos/App.app/Contents/MacOS/App",
                "/p/target",
            ),
        ] {
            assert_eq!(pid_file_dir(Path::new(exe), fallback), Path::new(expected));
        }
    }

    #[test]
    fn installed_apps_use_the_fallback_dir() {
        let fallback = Path::new("/data/logs");
        for exe in [
            "/Applications/App.app/Contents/MacOS/App",
            "/usr/local/bin/app",
            "/home/me/target-app/app",
        ] {
            assert_eq!(pid_file_dir(Path::new(exe), fallback), fallback);
        }
    }

    #[test]
    fn exit_cleanup_only_removes_our_own_pid_file() {
        let dir = std::env::temp_dir().join(format!("connector-pid-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".connector.json");

        std::fs::write(&path, r#"{"pid": 41}"#).unwrap();
        remove_own_pid_file(&path, 42);
        assert!(path.exists(), "another instance's file is kept");

        std::fs::write(&path, r#"{"pid": 42}"#).unwrap();
        remove_own_pid_file(&path, 42);
        assert!(!path.exists());

        remove_own_pid_file(&path, 42); // missing file is fine
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_running_instance_keeps_a_record_of_its_own() {
        let dir = Dir::new();
        let first = write_record(&dir.target(), started(1, 9555), |_| true).unwrap();
        assert_eq!(first, dir.target().join(".connector.json"));
        let second = write_record(&dir.target(), started(2, 9557), |_| true).unwrap();
        assert_eq!(second, dir.target().join(".connector-2.json"));
        assert_eq!(dir.found(), [1, 2]);
        for path in [first, second] {
            let text = std::fs::read_to_string(&path).unwrap();
            let record: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(record["pid_file"], path.to_str().unwrap());
        }

        // Once the first is gone, the next to start gets its name.
        write_record(&dir.target(), started(3, 9555), |pid| pid != 1).unwrap();
        assert_eq!(dir.found(), [3, 2]);
        // A process id can be taken again, but this port now serves 4.
        write_record(&dir.target(), started(4, 9555), |_| true).unwrap();
        assert_eq!(dir.found(), [4, 2]);
        std::fs::write(dir.target().join(".connector.json"), "{").unwrap();
        write_record(&dir.target(), started(5, 9559), |_| true).unwrap();
        assert_eq!(dir.found(), [5, 2]);
    }

    #[test]
    fn instances_that_start_together_do_not_replace_each_other() {
        let dir = Dir::new();
        let barrier = std::sync::Barrier::new(16);
        std::thread::scope(|scope| {
            for pid in 1..=16 {
                let (target, barrier) = (dir.target(), &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    write_record(&target, started(pid, 9000 + pid as u16), |_| true).unwrap();
                });
            }
        });
        let mut found = dir.found();
        found.sort_unstable();
        assert_eq!(found, (1..=16).collect::<Vec<_>>());
        let first = record_files(&dir.target()).remove(0);
        assert!(first.ends_with(".connector.json"));
        // Nothing unfinished stays behind.
        assert_eq!(std::fs::read_dir(dir.target()).unwrap().count(), 16);
    }

    #[test]
    fn a_name_taken_while_the_old_record_is_read_costs_nobody_a_record() {
        let dir = Dir::new();
        write_record(&dir.target(), started(1, 9555), |_| true).unwrap();
        let third = std::cell::OnceCell::new();
        let second = write_record(&dir.target(), started(2, 9557), |pid| {
            // 3 starts just as 2 finds that 1 is gone.
            if pid == 1 {
                third.get_or_init(|| {
                    write_record(&dir.target(), started(3, 9559), |pid| pid != 1).unwrap()
                });
            }
            pid != 1
        })
        .unwrap();
        assert_eq!(dir.found(), [2, 3]);
        assert_eq!(std::fs::read_dir(dir.target()).unwrap().count(), 2);

        // 3 does not know that 2 moved its record, and still removes it.
        let third = third.into_inner().unwrap();
        assert_eq!(third, second);
        remove_own_pid_file(&third, 3);
        assert_eq!(dir.found(), [2]);
        remove_own_pid_file(&second, 2);
        assert_eq!(std::fs::read_dir(dir.target()).unwrap().count(), 0);
    }

    #[test]
    fn only_records_of_dead_processes_are_removed() {
        let dir = Dir::new();
        std::fs::create_dir_all(dir.target()).unwrap();
        let kept = [
            ".connector-8.json",
            ".connector-8.json.tmp",
            ".connector-7.json.bak",
            ".connector-x.json",
            "app-7.json",
        ];
        for name in kept
            .iter()
            .chain(&[".connector-7.json", ".connector-7.json.tmp"])
        {
            std::fs::write(dir.target().join(name), "{}").unwrap();
        }
        write_record(&dir.target(), started(9, 9555), |pid| pid != 7).unwrap();
        let mut left: Vec<String> = std::fs::read_dir(dir.target())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let mut expected = kept.map(str::to_owned).to_vec();
        expected.push(".connector.json".into());
        expected.sort();
        assert_eq!(left, expected);
    }

    #[test]
    fn a_failed_start_replaces_a_stale_record_but_not_a_live_one() {
        let dir = Dir::new();
        let failed = |pid: u32| json!({"pid": pid, "ws_port": 9700, "startup_error": "in use"});
        // Nothing there, or the app that wrote it is gone.
        write_record(&dir.target(), started(1, 9700), |_| true).unwrap();
        write_record(&dir.target(), failed(2), |pid| pid != 1).unwrap();
        assert_eq!(dir.found(), [2]);
        // A failed start does not block the next instance.
        write_record(&dir.target(), started(3, 9702), |_| true).unwrap();
        assert_eq!(dir.found(), [3]);
        // Beside a running connector it reports in a record of its own.
        write_record(&dir.target(), failed(4), |_| true).unwrap();
        assert_eq!(dir.found(), [3, 4]);
        let records = discover_instances(&dir.0, None, None);
        assert_eq!(records[0].startup_error, None);
        assert_eq!(records[1].startup_error.as_deref(), Some("in use"));
    }
}
