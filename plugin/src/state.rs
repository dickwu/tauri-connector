//! Shared plugin state accessible from Tauri commands and WebSocket handlers,
//! and the JSONL logs each run of the app writes.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::sync::Mutex;

use crate::workflow::journal::lock_within;
use serde::{Deserialize, Serialize};

mod dom;
pub use dom::*;

/// A captured console log entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub level: String,
    pub message: String,
    pub timestamp: u64,
    pub window_id: String,
}

/// A captured IPC event (when monitoring is active).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcEvent {
    pub command: String,
    pub args: serde_json::Value,
    pub timestamp: u64,
    pub duration_ms: Option<u64>,
    pub error: Option<String>,
}

/// A captured frontend event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventEntry {
    pub event: String,
    pub payload: serde_json::Value,
    pub timestamp: u64,
    pub window_id: String,
}

/// A captured frontend runtime event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeEntry {
    pub kind: String,
    pub level: String,
    pub message: String,
    pub timestamp: u64,
    pub window_id: String,
    pub data: serde_json::Value,
}

/// Shared mutable state for the plugin.
#[derive(Clone)]
pub struct PluginState {
    pub picker: Arc<crate::picker::PickerService>,
    pub screenshot: Arc<crate::screenshot::ScreenshotService>,
    pub capture: Arc<crate::capture::CaptureService>,
    pub workflow: Arc<crate::workflow::WorkflowService>,
    pub dom_cache: DomCache,
    pub pointed_element: Arc<Mutex<Option<serde_json::Value>>>,
    /// Where this instance keeps its logs, snapshots and workflow journal.
    pub log_dir: PathBuf,
    /// The directory all instances of the app share: `log_dir` or above it.
    root: PathBuf,
    /// Keeps other instances out of `log_dir` while any clone of this lives.
    _instance_lock: Arc<Option<File>>,
    pub console_writer: Arc<Mutex<LogWriter>>,
    pub ipc_writer: Arc<Mutex<LogWriter>>,
    pub event_writer: Arc<Mutex<LogWriter>>,
    pub runtime_writer: Arc<Mutex<LogWriter>>,
    pub debug_marks: Arc<Mutex<HashMap<String, u64>>>,
    pub snapshot_prune_lock: Arc<std::sync::Mutex<()>>,
    /// Serializes artifact manifest access: concurrent appends (parallel
    /// screenshots) and prune's read-rewrite must not interleave.
    pub artifact_manifest_lock: Arc<std::sync::Mutex<()>>,
}

impl PluginState {
    /// Create a new `PluginState` that logs to `root`, or to
    /// `root/instances/<pid>` while another running instance of the app has
    /// `root`. [`Self::log_dir`] is the directory in use.
    pub fn new(root: PathBuf) -> Result<Self, String> {
        let (log_dir, instance_lock) = claim_log_dir(&root, LOCK_WAIT)?;
        prune_instances(&root);
        retire_logs(&root, &log_dir);
        record_executable(&log_dir);
        let writer = |source: LogSource| {
            LogWriter::open(RunLogs::current(&log_dir).path(source))
                .map(|writer| Arc::new(Mutex::new(writer)))
                .map_err(|e| format!("failed to open {}.log: {e}", source.name()))
        };
        let console_writer = writer(LogSource::Console)?;
        let ipc_writer = writer(LogSource::Ipc)?;
        let event_writer = writer(LogSource::Events)?;
        let runtime_writer = writer(LogSource::Runtime)?;

        Ok(Self {
            picker: Arc::new(crate::picker::PickerService::default()),
            screenshot: Arc::new(crate::screenshot::ScreenshotService::default()),
            capture: Arc::new(crate::capture::CaptureService::default()),
            workflow: Arc::new(crate::workflow::WorkflowService::new(
                log_dir.join("workflow"),
            )),
            dom_cache: DomCache::default(),
            pointed_element: Arc::new(Mutex::new(None)),
            log_dir,
            root,
            _instance_lock: Arc::new(instance_lock),
            console_writer,
            ipc_writer,
            event_writer,
            runtime_writer,
            debug_marks: Arc::new(Mutex::new(HashMap::new())),
            snapshot_prune_lock: Arc::new(std::sync::Mutex::new(())),
            artifact_manifest_lock: Arc::new(std::sync::Mutex::new(())),
        })
    }

    /// Where all instances of the app keep their artifacts. An artifact is
    /// compared with later ones, so it outlives the instance that made it.
    pub fn artifacts_dir(&self) -> PathBuf {
        self.root.join("artifacts")
    }

    pub async fn push_logs(&self, entries: Vec<LogEntry>) {
        self.console_writer.lock().await.append(&entries);
    }

    pub async fn push_ipc_event(&self, event: IpcEvent) {
        self.ipc_writer.lock().await.append(&[event]);
    }

    pub async fn push_event(&self, entry: EventEntry) {
        self.event_writer.lock().await.append(&[entry]);
    }

    pub async fn push_runtime(&self, entry: RuntimeEntry) {
        self.runtime_writer.lock().await.append(&[entry]);
    }

    fn writer(&self, source: LogSource) -> &Mutex<LogWriter> {
        match source {
            LogSource::Console => &self.console_writer,
            LogSource::Ipc => &self.ipc_writer,
            LogSource::Events => &self.event_writer,
            LogSource::Runtime => &self.runtime_writer,
        }
    }

    /// The newest `limit` entries of this run's log that `keep` accepts. `keep`
    /// parses one line and returns `None` to skip it.
    ///
    /// The writer waits only while the files are opened; reading and parsing
    /// them happens on a blocking thread.
    pub async fn read_log<T: Send + 'static>(
        &self,
        source: LogSource,
        limit: usize,
        keep: impl Fn(&str) -> Option<T> + Send + 'static,
    ) -> LogTail<T> {
        let (files, dropped, lost) = {
            let writer = self.writer(source).lock().await;
            (open_log(&writer.path), writer.dropped, writer.lost.clone())
        };
        let mut tail = tokio::task::spawn_blocking(move || read_tail(files, limit, keep))
            .await
            .unwrap_or_default();
        tail.dropped = dropped && !tail.truncated;
        tail.lost = lost;
        tail
    }

    /// [`Self::read_log`] for the last finished run of this executable that
    /// logged anything, with the file it read. `None` when there is no such run.
    pub async fn read_previous_log<T: Send + 'static>(
        &self,
        source: LogSource,
        limit: usize,
        keep: impl Fn(&str) -> Option<T> + Send + 'static,
    ) -> Option<(PathBuf, LogTail<T>)> {
        let (root, own) = (self.root.clone(), self.log_dir.clone());
        tokio::task::spawn_blocking(move || {
            let path = last_finished_run(&root, &own, LOCK_WAIT)?.path(source);
            let tail = read_tail(open_log(&path), limit, keep);
            Some((path, tail))
        })
        .await
        .unwrap_or_default()
    }

    /// Delete the entries this run has logged so far.
    pub async fn clear_log(&self, source: LogSource) -> io::Result<()> {
        self.writer(source).lock().await.clear()
    }

    pub async fn set_pointed_element(&self, element: serde_json::Value) {
        *self.pointed_element.lock().await = Some(element);
    }

    pub async fn take_pointed_element(&self) -> Option<serde_json::Value> {
        self.pointed_element.lock().await.take()
    }
}

#[cfg(test)]
impl PluginState {
    /// End this run, so that the next one can take over its directory. A child
    /// that another test has just forked keeps a copy of the lock until it
    /// reaches exec: wait for that too.
    pub(crate) fn stop(self) {
        let dir = self.log_dir.clone();
        drop(self);
        assert!(
            is_finished(&dir, Duration::from_secs(30)),
            "a clone of the state is left"
        );
    }
}

/// The JSONL logs of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogSource {
    Console,
    Ipc,
    Events,
    Runtime,
}

impl LogSource {
    pub const ALL: [Self; 4] = [Self::Console, Self::Ipc, Self::Events, Self::Runtime];

    pub fn name(self) -> &'static str {
        match self {
            Self::Console => "console",
            Self::Ipc => "ipc",
            Self::Events => "events",
            Self::Runtime => "runtime",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|source| source.name() == name)
    }
}

/// Entries read from the end of a log, oldest first.
#[derive(Debug)]
pub struct LogTail<T> {
    pub entries: Vec<T>,
    /// Older entries matched too, but the limit was reached.
    pub truncated: bool,
    /// The run logged more than is kept, so older matches may be gone.
    pub dropped: bool,
    /// How many entries at most could not be written, and why not.
    pub lost: Option<(usize, String)>,
}

impl<T> Default for LogTail<T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            truncated: false,
            dropped: false,
            lost: None,
        }
    }
}

const INSTANCES: &str = "instances";
const INSTANCE_LOCK: &str = "instance.lock";
/// Directories of finished runs kept for post-mortems, besides the root.
const KEPT_INSTANCES: usize = 5;
/// How long to wait before a locked directory counts as in use. The process
/// that had it may still be exiting, one of its children may not have reached
/// exec, or a read is just checking it. While an instance really runs, a second
/// start and a read of the previous run wait this long for nothing.
const LOCK_WAIT: Duration = Duration::from_millis(250);

/// Lock `dir` for this instance. `None`: a running instance has it.
fn lock_instance(dir: &Path, wait: Duration) -> io::Result<Option<File>> {
    // Windows does not lock a file that is only open to append.
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(INSTANCE_LOCK))?;
    Ok(lock_within(&file, wait)?.then_some(file))
}

/// Whether no running instance uses `dir`, or stops using it within `wait`. A
/// lock that cannot be checked counts as held.
fn is_finished(dir: &Path, wait: Duration) -> bool {
    matches!(lock_instance(dir, wait), Ok(Some(_)))
}

/// The directory this process logs to and the lock that reserves it.
fn claim_log_dir(root: &Path, wait: Duration) -> Result<(PathBuf, Option<File>), String> {
    let own = root.join(INSTANCES).join(std::process::id().to_string());
    for dir in [root, &own] {
        fs::create_dir_all(dir).map_err(|e| format!("failed to create log dir: {e}"))?;
        match lock_instance(dir, wait) {
            Ok(None) => {}
            Ok(lock) => return Ok((dir.to_path_buf(), lock)),
            Err(e) => {
                eprintln!(
                    "[connector] Cannot lock {}: {e}. A second instance of this app would write to the same logs",
                    dir.display()
                );
                return Ok((dir.to_path_buf(), None));
            }
        }
    }
    // Nobody but this process logs there.
    Ok((own, None))
}

fn instance_dirs(root: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(root.join(INSTANCES))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
}

/// Delete the directories of finished runs in `instances`, except the newest
/// few. One with `artifacts` stays as well: that is where the CLI up to 0.17.12
/// saves the screenshots it takes of such an instance.
fn prune_instances(root: &Path) {
    let mut finished: Vec<(SystemTime, PathBuf)> = instance_dirs(root)
        .filter(|dir| !dir.join("artifacts").exists())
        .filter_map(|dir| {
            let changed = fs::metadata(&dir).ok()?.modified().ok()?;
            // A new entry in a log does not change the directory.
            let last_entry = RunLogs::current(&dir).last_entry_at();
            Some((last_entry.map_or(changed, |at| at.max(changed)), dir))
        })
        .filter(|(_, dir)| is_finished(dir, Duration::ZERO))
        .collect();
    finished.sort_by_key(|(last_used, _)| std::cmp::Reverse(*last_used));
    for (_, dir) in finished.iter().skip(KEPT_INSTANCES) {
        let _ = fs::remove_dir_all(dir);
    }
}

/// The logs of one run: `<name>.log` for the run that used `dir` last, and
/// `<name>.prev.log` for the one before it. `executable.txt` and
/// `executable.prev.txt` say which executable that was.
struct RunLogs {
    dir: PathBuf,
    suffix: &'static str,
}

impl RunLogs {
    fn current(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            suffix: "",
        }
    }

    fn previous(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            suffix: ".prev",
        }
    }

    fn path(&self, source: LogSource) -> PathBuf {
        self.dir
            .join(format!("{}{}.log", source.name(), self.suffix))
    }

    fn record(&self) -> PathBuf {
        self.dir.join(format!("executable{}.txt", self.suffix))
    }

    /// The recorded path. Runs of plugins up to 0.17.12 have none.
    fn executable(&self) -> Option<Vec<u8>> {
        fs::read(self.record()).ok().filter(|path| !path.is_empty())
    }

    /// Make these the logs at `to`, in place of the ones there. All files move
    /// together, so that logs are never a mix of two runs.
    fn move_to(&self, to: &Self) {
        for (from, to) in self.files().zip(to.files()) {
            if let Err(e) = move_file(&from, &to) {
                eprintln!(
                    "[connector] Cannot keep the last run's {}: {e}",
                    from.display()
                );
            }
        }
    }

    fn files(&self) -> impl Iterator<Item = PathBuf> {
        LogSource::ALL
            .into_iter()
            .flat_map(|source| parts(&self.path(source)))
            .chain([self.record()])
    }

    /// When the run last logged something, `None` if it never did.
    fn last_entry_at(&self) -> Option<SystemTime> {
        LogSource::ALL
            .into_iter()
            .flat_map(|source| parts(&self.path(source)))
            .filter_map(|path| fs::metadata(path).ok())
            .filter(|file| file.len() > 0)
            .filter_map(|file| file.modified().ok())
            .max()
    }
}

/// Start with empty logs, so `logs -l error` never reports an earlier run's
/// entries as current. The last run that logged anything stays readable.
fn retire_logs(root: &Path, dir: &Path) {
    let (current, previous) = (RunLogs::current(dir), RunLogs::previous(dir));
    if current.last_entry_at().is_none() {
        return;
    }
    // Apps built in several worktrees take turns here. A newer run of one does
    // not replace the last run of another.
    if previous.last_entry_at().is_some() && previous.executable() != current.executable() {
        let kept = root.join(INSTANCES).join(uuid::Uuid::new_v4().to_string());
        if fs::create_dir_all(&kept).is_ok() {
            previous.move_to(&RunLogs::current(&kept));
        }
    }
    current.move_to(&previous);
}

/// Rename `from` to `to`, or delete `to` if there is no `from`. Windows can
/// refuse both while another program, such as a log viewer, has the file open:
/// copy and empty it then. `from` is emptied even if it could not be copied,
/// because what stays in it would count as logged by the next run.
fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    if !from.exists() {
        return match fs::remove_file(to) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => File::create(to).map(drop),
            _ => Ok(()),
        };
    }
    let copied = File::open(from).and_then(|mut file| {
        let mut copy = File::create(to)?;
        io::copy(&mut file, &mut copy)?;
        // The time of the last entry puts the runs in order.
        copy.set_modified(file.metadata()?.modified()?)
    });
    File::create(from)?;
    copied
}

/// Note which executable logs in `dir` from now on.
fn record_executable(dir: &Path) {
    let path = std::env::current_exe().unwrap_or_default();
    let path = fs::canonicalize(&path).unwrap_or(path);
    let record = RunLogs::current(dir).record();
    let _ = fs::write(record, path.as_os_str().as_encoded_bytes());
}

/// The last finished run of this executable that logged anything. Usually the
/// one this run replaced in its own directory, but a run that started while its
/// predecessor was still exiting has logged in a directory of its own. An app
/// built in another worktree shares these directories; its runs do not count.
fn last_finished_run(root: &Path, own: &Path, wait: Duration) -> Option<RunLogs> {
    let this = RunLogs::current(own).executable();
    let mut runs = vec![RunLogs::previous(own)];
    for dir in std::iter::once(root.to_path_buf()).chain(instance_dirs(root)) {
        if dir == own {
            continue;
        }
        if is_finished(&dir, wait) {
            runs.push(RunLogs::current(&dir));
        }
        runs.push(RunLogs::previous(&dir));
    }
    runs.into_iter()
        .filter(|run| match (run.executable(), &this) {
            (Some(executable), Some(this)) => executable == *this,
            _ => true,
        })
        .filter_map(|run| Some((run.last_entry_at()?, run)))
        .max_by_key(|(at, _)| *at)
        .map(|(_, run)| run)
}

/// Size at which a log is set aside as `<name>.1.log`. The one set aside
/// before is deleted, so a long run keeps its newest 4 to 8 MiB per source.
const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;

/// The files of the log at `path`, newest first.
fn parts(path: &Path) -> [PathBuf; 2] {
    [path.to_path_buf(), path.with_extension("1.log")]
}

fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

/// Appends entries to one of this run's logs.
pub struct LogWriter {
    path: PathBuf,
    file: File,
    bytes: u64,
    /// Entries of this run were deleted because the log grew too long.
    dropped: bool,
    /// The last write failed, perhaps after half a line.
    broken_off: bool,
    /// How many entries at most failed writes have lost, and why the last failed.
    lost: Option<(usize, String)>,
}

impl LogWriter {
    fn open(path: PathBuf) -> io::Result<Self> {
        let file = open_append(&path)?;
        Ok(Self {
            bytes: file.metadata()?.len(),
            path,
            file,
            dropped: false,
            broken_off: false,
            lost: None,
        })
    }

    pub(crate) fn append<T: Serialize>(&mut self, entries: &[T]) {
        let mut lines = Vec::new();
        if self.broken_off {
            // An entry on the same line could not be read either.
            lines.push(b'\n');
        }
        for mut line in entries.iter().flat_map(serde_json::to_vec) {
            lines.append(&mut line);
            lines.push(b'\n');
        }
        if self.bytes >= MAX_LOG_BYTES {
            self.roll_over();
        }
        match self.file.write_all(&lines) {
            Ok(()) => {
                self.bytes += lines.len() as u64;
                self.broken_off = false;
            }
            Err(e) => {
                let lost = self.lost.take().map_or(0, |(lost, _)| lost);
                self.lost = Some((lost + entries.len(), e.to_string()));
                self.broken_off = true;
            }
        }
    }

    /// Set the full log aside and go on with an empty one. While that fails
    /// (Windows cannot rename a file some programs hold open), the log keeps
    /// growing and the next append tries again.
    fn roll_over(&mut self) {
        let [current, older] = parts(&self.path);
        let replaces = older.exists();
        if fs::rename(&current, &older).is_ok() {
            self.dropped |= replaces;
        }
        if let Ok(file) = open_append(&current) {
            self.bytes = file.metadata().map_or(0, |file| file.len());
            self.file = file;
        }
    }

    fn clear(&mut self) -> io::Result<()> {
        let [current, older] = parts(&self.path);
        // Truncated through a handle of its own: Windows does not let one that
        // is only open to append shorten the file.
        File::create(&current)?;
        self.file = open_append(&current)?;
        self.bytes = 0;
        self.broken_off = false;
        match fs::remove_file(older) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => (self.dropped, self.lost) = (false, None),
        }
        Ok(())
    }
}

/// The files of the log at `path` with their lengths, newest first.
fn open_log(path: &Path) -> Vec<(File, u64)> {
    parts(path)
        .iter()
        .filter_map(|path| {
            let file = File::open(path).ok()?;
            let length = file.metadata().ok()?.len();
            Some((file, length))
        })
        .collect()
}

/// The newest `limit` entries that `keep` accepts, read from the end so that a
/// long log costs no more than the entries asked for.
fn read_tail<T>(
    files: Vec<(File, u64)>,
    limit: usize,
    keep: impl Fn(&str) -> Option<T>,
) -> LogTail<T> {
    let mut tail = LogTail::default();
    for (mut file, length) in files {
        // A read fails when the log is cleared meanwhile: its entries are gone.
        let _ = lines_from_end(&mut file, length, |line| {
            let Some(entry) = std::str::from_utf8(line).ok().and_then(&keep) else {
                return true;
            };
            if tail.entries.len() == limit {
                tail.truncated = true;
                return false;
            }
            tail.entries.push(entry);
            true
        });
        if tail.truncated {
            break;
        }
    }
    tail.entries.reverse();
    tail
}

const READ_BLOCK: u64 = 64 * 1024;

/// Hand the lines in the first `end` bytes of `file` to `visit`, last line
/// first, until it returns false.
fn lines_from_end(
    file: &mut File,
    mut end: u64,
    mut visit: impl FnMut(&[u8]) -> bool,
) -> io::Result<()> {
    // What has been read of a line that starts in an earlier block.
    let mut rest = Vec::new();
    while end > 0 {
        let mut block = vec![0; end.min(READ_BLOCK) as usize];
        end -= block.len() as u64;
        file.seek(SeekFrom::Start(end))?;
        file.read_exact(&mut block)?;
        let mut unsearched = block.len();
        block.append(&mut rest);
        while let Some(at) = block[..unsearched].iter().rposition(|byte| *byte == b'\n') {
            if !visit(&block[at + 1..]) {
                return Ok(());
            }
            block.truncate(at);
            unsearched = at;
        }
        rest = block;
    }
    visit(&rest);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir() -> PathBuf {
        std::env::temp_dir().join(format!("connector-state-{}", uuid::Uuid::new_v4()))
    }

    fn log(message: impl Into<String>) -> LogEntry {
        LogEntry {
            level: "log".into(),
            message: message.into(),
            timestamp: 1,
            window_id: "main".into(),
        }
    }

    fn message(line: &str) -> Option<String> {
        Some(serde_json::from_str::<LogEntry>(line).ok()?.message)
    }

    async fn messages(state: &PluginState) -> Vec<String> {
        state
            .read_log(LogSource::Console, 100, message)
            .await
            .entries
    }

    async fn previous_messages(state: &PluginState) -> Option<Vec<String>> {
        let (_, tail) = state
            .read_previous_log(LogSource::Console, 100, message)
            .await?;
        Some(tail.entries)
    }

    #[tokio::test]
    async fn a_second_running_instance_logs_in_its_own_directory() {
        let root = test_dir();
        let first = PluginState::new(root.clone()).unwrap();
        first.push_logs(vec![log("first")]).await;
        let second = PluginState::new(root.clone()).unwrap();
        second.push_logs(vec![log("second")]).await;
        assert_eq!(first.log_dir, root);
        let own = root.join("instances").join(std::process::id().to_string());
        assert_eq!(second.log_dir, own);
        for state in [&first, &second] {
            assert_eq!(state.artifacts_dir(), root.join("artifacts"));
        }
        assert_eq!(messages(&first).await, ["first"]);
        assert_eq!(messages(&second).await, ["second"]);
        for source in LogSource::ALL {
            assert!(own.join(format!("{}.log", source.name())).is_file());
        }
        drop((first, second));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_child_that_has_not_reached_exec_only_delays_a_restart() {
        use std::os::unix::process::CommandExt;
        let root = test_dir();
        let wait = Duration::from_secs(30);
        let (_, old) = claim_log_dir(&root, wait).unwrap();
        let (mut forked, signal) = io::pipe().unwrap();
        let child = std::thread::spawn(move || {
            let mut command = std::process::Command::new("true");
            // SAFETY: only write and nanosleep run between fork and exec. The
            // child holds a copy of the directory lock until it reaches exec.
            unsafe {
                command.pre_exec(move || {
                    (&signal).write_all(b"x")?;
                    std::thread::sleep(Duration::from_millis(50));
                    Ok(())
                });
            }
            command.status()
        });
        forked.read_exact(&mut [0]).unwrap();
        drop(old);
        let (dir, restarted) = claim_log_dir(&root, wait).unwrap();
        assert_eq!(dir, root);
        assert!(restarted.is_some());
        assert!(child.join().unwrap().unwrap().success());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_finished_run_is_found_while_another_read_checks_its_directory() {
        let root = test_dir();
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("console.log"), "{}\n").unwrap();
        let checking = lock_instance(&root, Duration::ZERO).unwrap().unwrap();
        let other = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            drop(checking);
        });
        let own = root.join(INSTANCES).join("1");
        assert!(last_finished_run(&root, &own, Duration::from_secs(30)).is_some());
        other.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn the_previous_run_is_found_wherever_it_logged() {
        let root = test_dir();
        let slow = PluginState::new(root.clone()).unwrap();
        slow.push_logs(vec![log("slow to exit")]).await;
        let restarted = PluginState::new(root.clone()).unwrap();
        assert_ne!(restarted.log_dir, root);
        assert_eq!(
            previous_messages(&restarted).await,
            None,
            "a running instance is not a previous run"
        );
        slow.stop();
        assert_eq!(
            previous_messages(&restarted).await.unwrap(),
            ["slow to exit"]
        );

        // File times order the runs.
        std::thread::sleep(Duration::from_millis(20));
        restarted.push_logs(vec![log("restarted")]).await;
        restarted.stop();
        let third = PluginState::new(root.clone()).unwrap();
        assert_eq!(third.log_dir, root);
        assert_eq!(
            previous_messages(&third).await.unwrap(),
            ["restarted"],
            "not the older run that used the same directory"
        );
        drop(third);
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn the_previous_run_is_one_of_the_same_executable() {
        let root = test_dir();
        let run_elsewhere = async |entry: &str| {
            let state = PluginState::new(root.clone()).unwrap();
            fs::write(state.log_dir.join("executable.txt"), "/other/worktree/app").unwrap();
            state.push_logs(vec![log(entry)]).await;
            state
        };
        let crashed = PluginState::new(root.clone()).unwrap();
        crashed.push_logs(vec![log("crashed here")]).await;
        crashed.stop();
        // The other worktree's app takes over the directory, and is then built
        // and started again.
        for entry in ["other", "other, rebuilt"] {
            std::thread::sleep(Duration::from_millis(20));
            run_elsewhere(entry).await.stop();
        }
        let other = run_elsewhere("other, running").await;
        let restarted = PluginState::new(root.clone()).unwrap();
        assert_ne!(restarted.log_dir, root);
        assert_eq!(
            previous_messages(&restarted).await.unwrap(),
            ["crashed here"]
        );

        std::thread::sleep(Duration::from_millis(20));
        let unrecorded = root.join(INSTANCES).join("unrecorded");
        fs::create_dir_all(&unrecorded).unwrap();
        let line = serde_json::to_string(&log("older plugin")).unwrap();
        fs::write(unrecorded.join("console.log"), line).unwrap();
        assert_eq!(
            previous_messages(&restarted).await.unwrap(),
            ["older plugin"],
            "it may have been the same executable"
        );
        drop((other, restarted));
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn previous_logs_are_never_a_mix_of_two_runs() {
        let root = test_dir();
        let run = PluginState::new(root.clone()).unwrap();
        run.push_logs(vec![log("one")]).await;
        run.push_event(EventEntry {
            event: "saved".into(),
            payload: serde_json::Value::Null,
            timestamp: 1,
            window_id: "main".into(),
        })
        .await;
        run.stop();
        let run = PluginState::new(root.clone()).unwrap();
        run.push_logs(vec![log("two")]).await;
        run.stop();
        // Neither this run nor the next logs anything, so "two" stays previous.
        PluginState::new(root.clone()).unwrap().stop();
        let run = PluginState::new(root.clone()).unwrap();
        assert_eq!(previous_messages(&run).await.unwrap(), ["two"]);
        let (_, events) = run
            .read_previous_log(LogSource::Events, 10, |line| {
                serde_json::from_str::<EventEntry>(line).ok()
            })
            .await
            .unwrap();
        assert!(events.entries.is_empty(), "{events:?}");
        drop(run);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_the_newest_finished_instance_directories_are_kept() {
        let root = test_dir();
        let instance = |name: &str| {
            let dir = root.join(INSTANCES).join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("console.log"), "{}\n").unwrap();
            dir
        };
        let running = lock_instance(&instance("running"), Duration::ZERO)
            .unwrap()
            .unwrap();
        let picture = instance("pictures").join("artifacts/screenshots/1.png");
        fs::create_dir_all(picture.parent().unwrap()).unwrap();
        fs::write(&picture, "from an older CLI").unwrap();
        for n in 0..KEPT_INSTANCES + 2 {
            std::thread::sleep(Duration::from_millis(20));
            instance(&n.to_string());
        }
        std::thread::sleep(Duration::from_millis(20));
        // The first still logs, the second never has, the third takes a snapshot.
        let dirs = root.join(INSTANCES);
        fs::write(dirs.join("0/console.log"), "{}\n{}\n").unwrap();
        fs::write(dirs.join("1/console.log"), "").unwrap();
        fs::create_dir(dirs.join("2/snapshots")).unwrap();
        let state = PluginState::new(root.clone()).unwrap();
        let mut left: Vec<String> = instance_dirs(&root)
            .map(|dir| dir.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["0", "2", "4", "5", "6", "pictures", "running"]);
        assert!(picture.is_file());
        drop((state, running));
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_long_log_keeps_its_newest_entries_within_a_size_limit() {
        let root = test_dir();
        let state = PluginState::new(root.clone()).unwrap();
        let filler = "x".repeat(1024 * 1024);
        let push = async |n: usize| state.push_logs(vec![log(format!("{n} {filler}"))]).await;
        let number = |line: &str| message(line)?.split(' ').next()?.parse::<usize>().ok();
        let read = async |limit| state.read_log(LogSource::Console, limit, number).await;

        for n in 0..6 {
            push(n).await;
        }
        assert!(root.join("console.1.log").is_file());
        let all = read(100).await;
        assert_eq!(all.entries, [0, 1, 2, 3, 4, 5], "a read spans both files");
        assert!(!all.truncated && !all.dropped);

        for n in 6..14 {
            push(n).await;
        }
        let all = read(100).await;
        let first = all.entries[0];
        assert!((5..=9).contains(&first), "{:?}", all.entries);
        assert_eq!(all.entries, (first..14).collect::<Vec<_>>());
        assert!(!all.truncated && all.dropped, "older entries are gone");
        let newest = read(5).await;
        assert_eq!(newest.entries, [9, 10, 11, 12, 13]);
        assert!(newest.truncated);

        state.stop();
        let state = PluginState::new(root.clone()).unwrap();
        let (_, previous) = state
            .read_previous_log(LogSource::Console, 100, number)
            .await
            .unwrap();
        assert_eq!(previous.entries, all.entries, "both files were kept");
        drop(state);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn logs_that_cannot_be_renamed_do_not_count_as_this_runs() {
        use std::os::unix::fs::PermissionsExt;
        let root = test_dir();
        let run = async |entry: &str| {
            let state = PluginState::new(root.clone()).unwrap();
            state.push_logs(vec![log(entry)]).await;
            state.stop();
        };
        for entry in ["one", "two"] {
            run(entry).await;
        }
        let line = |entry: &str| serde_json::to_string(&log(entry)).unwrap();
        fs::write(root.join("console.prev.1.log"), line("before one")).unwrap();
        let start_read_only = || {
            let mode = |mode| fs::set_permissions(&root, PermissionsExt::from_mode(mode)).unwrap();
            mode(0o555);
            let state = PluginState::new(root.clone()).unwrap();
            mode(0o755);
            state
        };
        let state = start_read_only();
        assert!(messages(&state).await.is_empty());
        assert_eq!(previous_messages(&state).await.unwrap(), ["two"]);

        // The copy is as old as the run, so a newer run is still found.
        state.push_logs(vec![log("three")]).await;
        state.stop();
        std::thread::sleep(Duration::from_millis(20));
        let newer = root.join(INSTANCES).join("newer");
        fs::create_dir_all(&newer).unwrap();
        fs::write(newer.join("console.log"), line("newer")).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let state = start_read_only();
        assert_eq!(previous_messages(&state).await.unwrap(), ["newer"]);

        // Not even if they cannot be copied.
        state.push_logs(vec![log("four")]).await;
        state.stop();
        fs::remove_file(root.join("console.prev.log")).unwrap();
        fs::create_dir(root.join("console.prev.log")).unwrap();
        let state = PluginState::new(root.clone()).unwrap();
        assert!(messages(&state).await.is_empty());
        drop(state);
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_entry_after_a_failed_write_is_kept_and_the_gap_is_reported() {
        let root = test_dir();
        let state = PluginState::new(root.clone()).unwrap();
        let read = async || state.read_log(LogSource::Console, 100, message).await;
        state.push_logs(vec![log("before")]).await;
        assert!(read().await.lost.is_none());
        {
            // A full disk takes half of an entry and then nothing.
            let mut writer = state.console_writer.lock().await;
            writer.file.write_all(b"{\"level\":\"lo").unwrap();
            writer.file = File::open(&writer.path).unwrap();
        }
        state.push_logs(vec![log("lost"), log("lost too")]).await;
        state.push_logs(vec![log("still full")]).await;
        assert_eq!(read().await.lost.unwrap().0, 3);
        state.console_writer.lock().await.file = open_append(&root.join("console.log")).unwrap();
        state.push_logs(vec![log("after")]).await;
        state.push_logs(vec![log("later")]).await;
        let tail = read().await;
        assert_eq!(tail.entries, ["before", "after", "later"]);
        let (count, reason) = tail.lost.unwrap();
        assert_eq!(count, 3);
        assert!(!reason.is_empty());
        let lines = fs::read_to_string(root.join("console.log")).unwrap();
        assert_eq!(lines.lines().count(), 4, "{lines}");

        state.console_writer.lock().await.file = File::open(root.join("console.log")).unwrap();
        state.push_logs(vec![log("lost")]).await;
        state.clear_log(LogSource::Console).await.unwrap();
        state.push_logs(vec![log("cleared")]).await;
        assert!(read().await.lost.is_none(), "a cleared log has no gap");
        let lines = fs::read_to_string(root.join("console.log")).unwrap();
        assert_eq!(lines.lines().count(), 1, "{lines}");
        drop(state);
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn clearing_a_log_empties_both_of_its_files_and_logging_goes_on() {
        let root = test_dir();
        let state = PluginState::new(root.clone()).unwrap();
        state
            .push_logs(vec![log("x".repeat(MAX_LOG_BYTES as usize))])
            .await;
        state.push_logs(vec![log("second file")]).await;
        assert!(root.join("console.1.log").is_file());
        state.clear_log(LogSource::Console).await.unwrap();
        assert!(!root.join("console.1.log").exists());
        assert_eq!(fs::metadata(root.join("console.log")).unwrap().len(), 0);
        state.push_logs(vec![log("after")]).await;
        assert_eq!(messages(&state).await, ["after"]);
        drop(state);
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn logging_goes_on_while_a_reader_is_still_parsing() {
        let root = test_dir();
        let state = PluginState::new(root.clone()).unwrap();
        state.push_logs(vec![log("before")]).await;
        let (parsing, started) = tokio::sync::oneshot::channel();
        let (finish, held) = std::sync::mpsc::channel::<()>();
        let parsing = std::sync::Mutex::new(Some(parsing));
        let reader = tokio::spawn({
            let state = state.clone();
            async move {
                state
                    .read_log(LogSource::Console, 10, move |line| {
                        if let Some(parsing) = parsing.lock().unwrap().take() {
                            parsing.send(()).unwrap();
                        }
                        let _ = held.recv();
                        message(line)
                    })
                    .await
            }
        });
        started.await.unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            state.push_logs(vec![log("meanwhile")]),
        )
        .await
        .expect("a reader must not hold the writer");
        drop(finish);
        assert_eq!(reader.await.unwrap().entries, ["before"]);
        assert_eq!(messages(&state).await, ["before", "meanwhile"]);
        drop(state);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lines_are_read_from_the_end_whatever_their_length() {
        let root = test_dir();
        fs::create_dir_all(&root).unwrap();
        let path = root.join("x.log");
        let block = READ_BLOCK as usize;
        let lengths = [0, 1, block - 1, block, block + 1, 3 * block, 7, 0, 5];
        let lines: Vec<String> = lengths
            .iter()
            .enumerate()
            .map(|(n, length)| format!("{n}{}", "é".repeat(length / 2)))
            .collect();
        for ending in ["", "\n"] {
            fs::write(&path, lines.join("\n") + ending).unwrap();
            for limit in 0..=lines.len() {
                let tail = read_tail(open_log(&path), limit, |line| {
                    (!line.is_empty()).then(|| line.to_string())
                });
                assert!(
                    tail.entries == lines[lines.len() - limit..],
                    "newest {limit}, {ending:?} at the end"
                );
                assert_eq!(tail.truncated, limit < lines.len());
            }
        }
        fs::remove_dir_all(root).unwrap();
    }
}
