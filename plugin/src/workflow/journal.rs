//! Bounded, single-owner durable workflow history. This is a record of facts,
//! not a transaction log: a dispatch intent never proves whether an effect ran.
//!
//! The host chooses the directory. Callers supply redacted report snapshots;
//! specs, input values, tool arguments and private fingerprint keys are never
//! included in the record format. Memory holds only an index; reports are read
//! back from the file.
//!
//! History never changes in silence. Lines without a readable record move to a
//! file of their own, and a full journal is copied aside before it shrinks to
//! the newest record of each run. [`Journal::notices`] names those files.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

const JOURNAL_FILE: &str = "events.jsonl";
/// The whole journal as it was when it last reached a limit.
const ARCHIVE_FILE: &str = "events.old.jsonl";
/// Starts the names of files with unreadable lines.
const DAMAGED_FILE: &str = "events.damaged-";
const KEY_FILE: &str = "fingerprint.key";
const LOCK_FILE: &str = "owner.lock";

/// Long enough for an owner that is still exiting to let go of the namespace.
const OWNER_WAIT: Duration = Duration::from_millis(500);

/// Older plugins read the same file and reject fields they do not know, so new
/// facts belong inside `report`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JournalRecord {
    pub run_id: String,
    pub revision: u64,
    pub event_seq: u64,
    pub event: String,
    pub app_instance_id: String,
    pub spec_hash: String,
    pub run_key_hash: String,
    pub principal_hash: String,
    /// Already-redacted public report. Never pass a workflow spec here.
    pub report: Value,
}

#[derive(Debug, Clone, Copy)]
pub struct JournalOptions {
    pub max_bytes: u64,
    pub max_records: usize,
    pub max_record_bytes: usize,
    pub queue_capacity: usize,
}

impl Default for JournalOptions {
    fn default() -> Self {
        Self {
            max_bytes: 64 * 1024 * 1024,
            max_records: 100_000,
            max_record_bytes: 64 * 1024,
            queue_capacity: 64,
        }
    }
}

#[derive(Debug, Clone)]
pub struct JournalError {
    code: &'static str,
    message: String,
}

impl JournalError {
    pub fn code(&self) -> &'static str {
        self.code
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    fn unavailable(message: impl Into<String>) -> Self {
        Self {
            code: "persistence_unavailable",
            message: message.into(),
        }
    }

    fn corrupt(message: impl Into<String>) -> Self {
        Self {
            code: "journal_corrupt",
            message: message.into(),
        }
    }
}

impl std::fmt::Display for JournalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code(), self.message)
    }
}

impl std::error::Error for JournalError {}

/// Which run a caller means.
pub enum Lookup {
    Run(String),
    Key(String),
}

enum Request {
    Append {
        record: JournalRecord,
        bytes: Vec<u8>,
        ack: oneshot::Sender<Result<(), JournalError>>,
    },
    Find {
        lookup: Lookup,
        reply: oneshot::Sender<Result<Option<JournalRecord>, JournalError>>,
    },
}

#[derive(Clone, Default)]
struct Notices(Arc<Mutex<Vec<String>>>);

impl Notices {
    fn report(&self, notice: String) {
        eprintln!("[connector] workflow journal: {notice}");
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(notice);
    }
}

struct Inner {
    sender: Option<mpsc::Sender<Request>>,
    writer: Option<JoinHandle<()>>,
    key: [u8; 32],
    max_record_bytes: usize,
    failed: Arc<AtomicBool>,
    notices: Notices,
    #[cfg(all(test, unix))]
    faults: Faults,
}

/// What happens to the next writes, in turn: see [`write_with_fault`].
#[cfg(test)]
type Faults = Arc<Mutex<std::collections::VecDeque<u8>>>;

impl Drop for Inner {
    fn drop(&mut self) {
        // Closing the last sender drains outstanding acknowledgements, then
        // joining releases the OS lock before another owner can open history.
        self.sender.take();
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

/// The files with records that the journal in this directory no longer has.
pub fn copies(directory: &Path) -> Vec<String> {
    let entries = fs::read_dir(directory).into_iter().flatten().flatten();
    let mut copies: Vec<String> = entries
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name == ARCHIVE_FILE || name.starts_with(DAMAGED_FILE) && name.ends_with(".jsonl")
        })
        .map(|entry| entry.path().display().to_string())
        .collect();
    copies.sort();
    copies
}

#[derive(Clone)]
pub struct Journal(Arc<Inner>);

impl Journal {
    pub fn open(directory: &Path) -> Result<Self, JournalError> {
        Self::open_with_options(directory, JournalOptions::default())
    }

    /// Initialization performs bounded blocking I/O; invoke during host setup
    /// or through spawn_blocking, never on the UI event loop during execution.
    pub fn open_with_options(
        directory: &Path,
        options: JournalOptions,
    ) -> Result<Self, JournalError> {
        if options.max_bytes == 0
            || options.max_records == 0
            || options.max_record_bytes == 0
            || options.queue_capacity == 0
        {
            return Err(JournalError::unavailable("invalid journal limits"));
        }
        private_directory(directory)?;
        let owner = take_ownership(&directory.join(LOCK_FILE))?;
        let path = directory.join(JOURNAL_FILE);
        let file = private_file(&path)?;
        let key = private_key(
            directory,
            file.metadata().map_err(failed_at(&path))?.len() != 0,
        )?;
        // Persist directory entries as well as key contents before acknowledging
        // any event, so recovery cannot silently generate a different identity.
        sync_directory(directory).map_err(failed_at(directory))?;
        let notices = Notices::default();
        #[cfg(test)]
        let faults = Faults::default();
        let mut log = Log {
            directory: directory.into(),
            path,
            file,
            options,
            index: Index::new(),
            bytes: 0,
            records: 0,
            notices: notices.clone(),
            #[cfg(test)]
            faults: faults.clone(),
        };
        log.scan()?;
        let (sender, mut receiver) = mpsc::channel(options.queue_capacity);
        let failed = Arc::new(AtomicBool::new(false));
        let writer_failed = failed.clone();
        let writer = std::thread::Builder::new()
            .name("connector-workflow-journal".into())
            .spawn(move || {
                let mut owner = Some(owner);
                while let Some(request) = receiver.blocking_recv() {
                    match request {
                        // An abandoned caller does not stop a write or allow replay.
                        Request::Append { record, bytes, ack } => {
                            let result = if owner.is_some() {
                                log.append(&record, &bytes)
                            } else {
                                Err(writer_has_failed())
                            };
                            // A record that does not continue its run is refused
                            // before any I/O. After any other error only a new
                            // scan can tell what the file holds, so this writer
                            // makes way for it and never writes again.
                            if matches!(&result, Err(error) if error.code != "journal_corrupt") {
                                writer_failed.store(true, Ordering::Release);
                                owner = None;
                            }
                            let _ = ack.send(result);
                        }
                        Request::Find { lookup, reply } => {
                            let _ = reply.send(log.find(&lookup));
                        }
                    }
                }
            })
            .map_err(failed_at(directory))?;
        Ok(Self(Arc::new(Inner {
            sender: Some(sender),
            writer: Some(writer),
            key,
            max_record_bytes: options.max_record_bytes,
            failed,
            notices,
            #[cfg(all(test, unix))]
            faults,
        })))
    }

    /// Whether only opening the journal again can make it writable.
    pub fn has_failed(&self) -> bool {
        self.0.failed.load(Ordering::Acquire)
            || self
                .0
                .sender
                .as_ref()
                .is_none_or(|sender| sender.is_closed())
    }

    #[cfg(all(test, unix))]
    pub(super) fn inject_faults(&self, faults: impl IntoIterator<Item = u8>) {
        self.0.faults.lock().unwrap().extend(faults);
    }

    /// What this journal had to move aside since it was opened, and where to.
    pub fn notices(&self) -> Vec<String> {
        self.0
            .notices
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Fingerprint the effective, default-expanded spec supplied by validation.
    /// Object order and top-level runKey do not affect identity. Transport
    /// waitMs belongs outside the spec and must never be supplied here.
    pub fn fingerprint(&self, effective_spec: &Value) -> Result<String, JournalError> {
        let mut value = effective_spec.clone();
        if let Some(object) = value.as_object_mut() {
            object.remove("runKey");
        }
        let bytes = serde_json::to_vec(&canonical(value))
            .map_err(|_| JournalError::unavailable("cannot fingerprint effective spec"))?;
        Ok(hmac_sha256(&self.0.key, &bytes))
    }

    /// The newest record of a run.
    pub async fn find(&self, lookup: Lookup) -> Result<Option<JournalRecord>, JournalError> {
        let (reply, result) = oneshot::channel();
        let sender = self.0.sender.as_ref().ok_or_else(writer_has_failed)?;
        sender
            .send(Request::Find { lookup, reply })
            .await
            .map_err(|_| writer_has_failed())?;
        result.await.map_err(|_| writer_has_failed())?
    }

    /// A bounded queue and explicit durable ack gate every new side effect.
    /// Errors must stop dispatch; errors after dispatch do not authorize retry.
    pub async fn append(&self, record: JournalRecord) -> Result<(), JournalError> {
        if self.has_failed() {
            return Err(writer_has_failed());
        }
        validate_record(&record)?;
        let mut buffer = BoundedBuffer {
            bytes: Vec::new(),
            remaining: self.0.max_record_bytes.saturating_sub(1),
        };
        serde_json::to_writer(&mut buffer, &record).map_err(|_| {
            JournalError::unavailable("journal record exceeds byte limit or cannot be encoded")
        })?;
        let mut bytes = buffer.bytes;
        bytes.push(b'\n');
        if bytes.len() > self.0.max_record_bytes {
            return Err(JournalError::unavailable(
                "journal record exceeds byte limit",
            ));
        }
        let (ack, result) = oneshot::channel();
        self.0
            .sender
            .as_ref()
            .ok_or_else(writer_has_failed)?
            .try_send(Request::Append { record, bytes, ack })
            .map_err(|_| JournalError::unavailable("journal queue is full or closed"))?;
        result.await.map_err(|_| writer_has_failed())?
    }
}

fn writer_has_failed() -> JournalError {
    JournalError::unavailable("an earlier write to the journal failed")
}

struct BoundedBuffer {
    bytes: Vec<u8>,
    remaining: usize,
}

impl Write for BoundedBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(std::io::Error::other("journal byte limit"));
        }
        self.bytes.extend_from_slice(bytes);
        self.remaining -= bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Where the newest record of a run is, and what the next one must continue.
struct LastRecord {
    offset: u64,
    len: usize,
    revision: u64,
    event_seq: u64,
    spec_hash: String,
    run_key_hash: String,
    principal_hash: String,
}

type Index = HashMap<String, LastRecord>;

/// The journal file as its writer thread sees it.
struct Log {
    directory: PathBuf,
    path: PathBuf,
    file: File,
    options: JournalOptions,
    index: Index,
    bytes: u64,
    records: usize,
    notices: Notices,
    #[cfg(test)]
    faults: Faults,
}

impl Log {
    /// Indexes the file from its start. Whatever is not a record moves aside.
    fn scan(&mut self) -> Result<(), JournalError> {
        self.index.clear();
        (self.bytes, self.records) = (0, 0);
        let mut file = &self.file;
        file.seek(SeekFrom::Start(0))
            .map_err(failed_at(&self.path))?;
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        let mut starts_line = true;
        let mut unreadable: Vec<Range<u64>> = Vec::new();
        loop {
            line.clear();
            Read::take(&mut reader, self.options.max_record_bytes as u64)
                .read_until(b'\n', &mut line)
                .map_err(failed_at(&self.path))?;
            if line.is_empty() {
                break;
            }
            let offset = self.bytes;
            self.bytes += line.len() as u64;
            // A line over the limit comes in parts, and none of them is a record.
            let is_whole = std::mem::replace(&mut starts_line, line.ends_with(b"\n"));
            let record = read_record(&line, &self.index).filter(|_| is_whole);
            if let Some(record) = record {
                remember(&mut self.index, &record, offset, line.len());
                self.records += 1;
            } else if let Some(part) = unreadable.last_mut().filter(|part| part.end == offset) {
                part.end = self.bytes;
            } else {
                unreadable.push(offset..self.bytes);
            }
        }
        if unreadable.is_empty() {
            return Ok(());
        }
        self.set_aside(&unreadable)
    }

    /// Moves the unreadable parts to a file of their own. Its name comes from
    /// the content, so a repeat after a crash changes nothing.
    fn set_aside(&mut self, unreadable: &[Range<u64>]) -> Result<(), JournalError> {
        let mut content = Vec::new();
        for part in unreadable {
            let len = (part.end - part.start) as usize;
            content.extend(self.read(part.start, len).map_err(failed_at(&self.path))?);
        }
        let hash = crate::artifacts::sha256_hex(&content);
        let aside = self
            .directory
            .join(format!("{DAMAGED_FILE}{}.jsonl", &hash[..12]));
        replace_file(&aside, |file| file.write_all(&content))?;
        let end = self.bytes;
        if let [tail] = unreadable
            && tail.end == end
        {
            // An interrupted write. The records before it stay where they are.
            self.bytes = tail.start;
            self.file
                .set_len(self.bytes)
                .and_then(|()| self.file.sync_all())
                .map_err(failed_at(&self.path))?;
        } else {
            let mut file = &self.file;
            replace_file(&self.path, |records| {
                let mut start = 0;
                for part in unreadable.iter().chain([&(end..end)]) {
                    file.seek(SeekFrom::Start(start))?;
                    std::io::copy(&mut file.take(part.start - start), records)?;
                    start = part.end;
                }
                Ok(())
            })?;
            self.file = private_file(&self.path)?;
            self.scan()?;
        }
        self.notices.report(format!(
            "{} bytes of {} could not be read, as after an interrupted write, and were moved to {}. The other {} records are still in use",
            content.len(),
            self.path.display(),
            aside.display(),
            self.records
        ));
        Ok(())
    }

    fn has_room(&self, len: usize) -> bool {
        self.records < self.options.max_records
            && len as u64 <= self.options.max_bytes.saturating_sub(self.bytes)
    }

    /// Copies the whole journal aside, then keeps the newest record of each
    /// run, newest runs first, up to half of each limit.
    fn shrink(&mut self) -> Result<(), JournalError> {
        let archive = self.directory.join(ARCHIVE_FILE);
        let mut file = &self.file;
        replace_file(&archive, |copy| {
            file.seek(SeekFrom::Start(0))?;
            std::io::copy(&mut file, copy).map(|_| ())
        })?;
        let mut runs: Vec<(u64, usize)> = self
            .index
            .values()
            .map(|last| (last.offset, last.len))
            .collect();
        let total = runs.len();
        runs.sort_unstable_by(|a, b| b.cmp(a));
        runs.truncate(self.options.max_records / 2);
        let mut bytes = 0;
        runs.retain(|(_, len)| {
            bytes += *len as u64;
            bytes <= self.options.max_bytes / 2
        });
        runs.reverse();
        replace_file(&self.path, |file| {
            runs.iter()
                .try_for_each(|(offset, len)| file.write_all(&self.read(*offset, *len)?))
        })?;
        self.file = private_file(&self.path)?;
        self.scan()?;
        self.notices.report(format!(
            "{} was full. It was copied to {} and now keeps the newest record of {} runs{}",
            self.path.display(),
            archive.display(),
            runs.len(),
            match total - runs.len() {
                0 => String::new(),
                older => format!("; {older} older runs are only in the copy"),
            }
        ));
        Ok(())
    }

    fn append(&mut self, record: &JournalRecord, bytes: &[u8]) -> Result<(), JournalError> {
        validate_sequence(record, &self.index)?;
        if !self.has_room(bytes.len()) {
            self.shrink()?;
            if !self.has_room(bytes.len()) {
                return Err(JournalError::unavailable(
                    "one record is larger than the whole journal may be",
                ));
            }
        }
        #[cfg(test)]
        let fault = self.faults.lock().unwrap().pop_front().unwrap_or(0);
        #[cfg(test)]
        write_with_fault(&mut self.file, bytes, fault).map_err(failed_at(&self.path))?;
        #[cfg(not(test))]
        write_durable(&mut self.file, bytes).map_err(failed_at(&self.path))?;
        remember(&mut self.index, record, self.bytes, bytes.len());
        self.bytes += bytes.len() as u64;
        self.records += 1;
        Ok(())
    }

    fn read(&self, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        let mut line = vec![0; len];
        let mut file = &self.file;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut line)?;
        Ok(line)
    }

    fn find(&self, lookup: &Lookup) -> Result<Option<JournalRecord>, JournalError> {
        let last = match lookup {
            Lookup::Run(run_id) => self.index.get(run_id),
            Lookup::Key(hash) => self
                .index
                .values()
                .filter(|last| last.run_key_hash == *hash)
                .max_by_key(|last| last.offset),
        };
        let Some(last) = last else { return Ok(None) };
        let line = self
            .read(last.offset, last.len)
            .map_err(failed_at(&self.path))?;
        serde_json::from_slice(&line).map(Some).map_err(|_| {
            JournalError::corrupt(format!(
                "{} was changed by another program",
                self.path.display()
            ))
        })
    }
}

fn remember(index: &mut Index, record: &JournalRecord, offset: u64, len: usize) {
    index.insert(
        record.run_id.clone(),
        LastRecord {
            offset,
            len,
            revision: record.revision,
            event_seq: record.event_seq,
            spec_hash: record.spec_hash.clone(),
            run_key_hash: record.run_key_hash.clone(),
            principal_hash: record.principal_hash.clone(),
        },
    );
}

/// The record on one line of the file. Without its final newline the write was
/// cut short, even when the rest of the line is valid.
fn read_record(line: &[u8], index: &Index) -> Option<JournalRecord> {
    let record = serde_json::from_slice(line.strip_suffix(b"\n")?).ok()?;
    validate_record(&record).ok()?;
    validate_sequence(&record, index).ok()?;
    Some(record)
}

fn validate_sequence(record: &JournalRecord, index: &Index) -> Result<(), JournalError> {
    if let Some(previous) = index.get(&record.run_id)
        && (record.revision <= previous.revision
            || record.event_seq <= previous.event_seq
            || record.spec_hash != previous.spec_hash
            || record.run_key_hash != previous.run_key_hash
            || record.principal_hash != previous.principal_hash)
    {
        return Err(JournalError::corrupt(
            "non-monotonic event or changed run identity",
        ));
    }
    Ok(())
}

fn validate_record(record: &JournalRecord) -> Result<(), JournalError> {
    if record.run_id.is_empty()
        || record.run_id.len() > 256
        || record.app_instance_id.is_empty()
        || record.app_instance_id.len() > 256
        || record.event.is_empty()
        || record.event.len() > 128
        || !record.report.is_object()
        || [
            &record.spec_hash,
            &record.run_key_hash,
            &record.principal_hash,
        ]
        .iter()
        .any(|hash| hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(JournalError::corrupt("invalid journal record metadata"));
    }
    Ok(())
}

/// Take an exclusive lock, blocking this thread for up to `wait` while another
/// holder has it. Returns whether the lock was taken; any error other than a
/// held lock is returned at once.
///
/// Wait even where nobody else should hold the lock: a child process keeps a
/// copy of every descriptor from fork until exec, so a lock this process has
/// just closed can look held for a moment.
pub(crate) fn lock_within(file: &File, wait: Duration) -> std::io::Result<bool> {
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(true),
            Err(TryLockError::Error(error)) => return Err(error),
            Err(TryLockError::WouldBlock) => {}
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        std::thread::sleep(remaining.min(Duration::from_millis(5)));
    }
}

/// The lock decides who owns the journal. The process ID in the file only names
/// the owner to whoever is refused.
fn take_ownership(path: &Path) -> Result<File, JournalError> {
    let mut owner = private_file(path)?;
    if lock_within(&owner, OWNER_WAIT).map_err(failed_at(path))? {
        owner
            .set_len(0)
            .and_then(|()| write!(owner, "{}", std::process::id()))
            .map_err(failed_at(path))?;
        return Ok(owner);
    }
    let holder = fs::read_to_string(path)
        .ok()
        .and_then(|pid| pid.trim().parse().ok())
        .filter(|pid| connector_client::discovery::pid_is_alive(*pid))
        .map_or("another process".into(), |pid: u32| {
            format!("process {pid}")
        });
    Err(JournalError::unavailable(format!(
        "{} is locked by {holder}. Only one running instance of an app can use this workflow history",
        path.display()
    )))
}

fn failed_at(path: &Path) -> impl FnOnce(std::io::Error) -> JournalError {
    move |error| JournalError::unavailable(format!("{}: {error}", path.display()))
}

#[cfg(unix)]
fn private_directory(path: &Path) -> Result<(), JournalError> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0 => Ok(()),
        Ok(_) => Err(JournalError::unavailable(format!(
            "{} must be a directory that only its owner can access (mode 700), not a symlink",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)
                .map_err(failed_at(path))?;
            private_directory(path)
        }
        Err(error) => Err(failed_at(path)(error)),
    }
}

#[cfg(not(unix))]
fn private_directory(_path: &Path) -> Result<(), JournalError> {
    Err(JournalError::unavailable(
        "private journal ACL enforcement is not available on this platform",
    ))
}

fn private_file(path: &Path) -> Result<File, JournalError> {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        validate_private_file(path, &metadata)?;
    }
    let mut options = OpenOptions::new();
    options.read(true).append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path).map_err(failed_at(path))?;
    validate_private_file(path, &file.metadata().map_err(failed_at(path))?)?;
    Ok(file)
}

fn validate_private_file(path: &Path, metadata: &fs::Metadata) -> Result<(), JournalError> {
    if !metadata.is_file() {
        return Err(JournalError::unavailable(format!(
            "{} must be a regular file, not a symlink",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if metadata.permissions().mode() & 0o077 != 0 || metadata.nlink() != 1 {
            return Err(JournalError::unavailable(format!(
                "{} must be a file that only its owner can access (mode 600), without hard links",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Writes a private file as a whole: after a crash it holds either its old or
/// its new content.
fn replace_file(
    path: &Path,
    write: impl FnOnce(&mut File) -> std::io::Result<()>,
) -> Result<(), JournalError> {
    let temporary = path.with_extension("tmp");
    let mut file = private_file(&temporary)?;
    // A crash may have left one behind.
    file.set_len(0)
        .and_then(|()| write(&mut file))
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&temporary, path))
        .and_then(|()| path.parent().map_or(Ok(()), sync_directory))
        .map_err(failed_at(path))
}

fn sync_directory(directory: &Path) -> std::io::Result<()> {
    File::open(directory)?.sync_all()
}

fn private_key(directory: &Path, has_history: bool) -> Result<[u8; 32], JournalError> {
    let path = directory.join(KEY_FILE);
    let mut key = [0; 32];
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.len() == 32 => {
            private_file(&path)?
                .read_exact(&mut key)
                .map_err(failed_at(&path))?;
            return Ok(key);
        }
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(failed_at(&path)(error));
        }
        _ if has_history => {
            return Err(JournalError::corrupt(format!(
                "{} is missing or damaged, so repeated runs can no longer be recognised. Restore it, or move {} away to start a new history",
                path.display(),
                directory.join(JOURNAL_FILE).display()
            )));
        }
        _ => {}
    }
    key[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    key[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    replace_file(&path, |file| file.write_all(&key))?;
    Ok(key)
}

fn canonical(value: Value) -> Value {
    match value {
        Value::Object(object) => Value::Object(
            object
                .into_iter()
                .map(|(key, value)| (key, canonical(value)))
                .collect::<BTreeMap<_, _>>()
                .into_iter()
                .collect(),
        ),
        Value::Array(array) => Value::Array(array.into_iter().map(canonical).collect()),
        value => value,
    }
}

fn sha256(bytes: &[u8]) -> Vec<u8> {
    let hex = crate::artifacts::sha256_hex(bytes);
    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let digit = |byte: u8| {
                if byte <= b'9' {
                    byte - b'0'
                } else {
                    byte - b'a' + 10
                }
            };
            digit(pair[0]) * 16 + digit(pair[1])
        })
        .collect()
}

fn hmac_sha256(key: &[u8], bytes: &[u8]) -> String {
    let shortened;
    let key = if key.len() > 64 {
        shortened = sha256(key);
        shortened.as_slice()
    } else {
        key
    };
    let mut inner = vec![0x36; 64];
    let mut outer = vec![0x5c; 64];
    for (i, byte) in key.iter().enumerate() {
        inner[i] ^= byte;
        outer[i] ^= byte;
    }
    inner.extend_from_slice(bytes);
    outer.extend_from_slice(&sha256(&inner));
    crate::artifacts::sha256_hex(&outer)
}

fn write_durable(file: &mut File, bytes: &[u8]) -> std::io::Result<()> {
    file.write_all(bytes)?;
    file.sync_data()
}

#[cfg(test)]
fn write_with_fault(file: &mut File, bytes: &[u8], fault: u8) -> std::io::Result<()> {
    match fault {
        1 => Err(std::io::Error::other("injected disk-full error")),
        2 => {
            file.write_all(&bytes[..bytes.len() / 2])?;
            Err(std::io::Error::other("injected partial write"))
        }
        3 => {
            file.write_all(bytes)?;
            Err(std::io::Error::other("injected sync failure"))
        }
        _ => write_durable(file, bytes),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::{PermissionsExt, symlink};

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("connector-journal-{}", uuid::Uuid::new_v4())))
        }

        fn records(&self, name: &str) -> Vec<JournalRecord> {
            let bytes = fs::read(self.0.join(name)).unwrap();
            bytes
                .split_inclusive(|byte| *byte == b'\n')
                .map(|line| serde_json::from_slice(line).unwrap())
                .collect()
        }

        fn stored(&self) -> Vec<JournalRecord> {
            self.records(JOURNAL_FILE)
        }

        /// Files with damaged records, in no particular order.
        fn set_aside(&self) -> Vec<PathBuf> {
            fs::read_dir(&self.0)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.to_string_lossy().contains("events.damaged-"))
                .collect()
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn record(revision: u64) -> JournalRecord {
        record_of("run-1", revision)
    }

    fn record_of(run_id: &str, revision: u64) -> JournalRecord {
        JournalRecord {
            run_id: run_id.into(),
            revision,
            event_seq: revision,
            event: "step_dispatch_intent".into(),
            app_instance_id: "instance-1".into(),
            spec_hash: "a".repeat(64),
            run_key_hash: crate::artifacts::sha256_hex(run_id.as_bytes()),
            principal_hash: "c".repeat(64),
            report: json!({"status":"running","completedSteps":0}),
        }
    }

    fn limited(directory: &TestDirectory, max_records: usize) -> Journal {
        let options = JournalOptions {
            max_records,
            ..Default::default()
        };
        Journal::open_with_options(&directory.0, options).unwrap()
    }

    async fn revision_of(journal: &Journal, run_id: &str) -> Option<u64> {
        let found = journal.find(Lookup::Run(run_id.into())).await.unwrap();
        found.map(|record| record.revision)
    }

    #[test]
    fn hmac_matches_rfc_4231_vectors() {
        assert_eq!(
            hmac_sha256(&[0x0b; 20], b"Hi There"),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            ),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn fingerprint_is_canonical_private_and_stable_across_reopen() {
        let directory = TestDirectory::new();
        let journal = Journal::open(&directory.0).unwrap();
        let spec = json!({"runKey":"key-1", "inputs":{"password":"low-entropy-secret", "a":1},"mode":"strict"});
        let fingerprint = journal.fingerprint(&spec).unwrap();
        assert_eq!(fingerprint, journal.fingerprint(&json!({"mode":"strict","inputs":{"a":1,"password":"low-entropy-secret"},"runKey":"key-2"})).unwrap());
        assert_ne!(
            fingerprint,
            journal
                .fingerprint(&json!({"inputs":{"password":"changed","a":1},"mode":"strict"}))
                .unwrap()
        );
        assert_ne!(
            fingerprint,
            journal
                .fingerprint(
                    &json!({"inputs":{"password":"low-entropy-secret","a":1},"mode":"task"})
                )
                .unwrap()
        );
        drop(journal);
        let journal = Journal::open(&directory.0).unwrap();
        assert_eq!(fingerprint, journal.fingerprint(&spec).unwrap());
        let other_directory = TestDirectory::new();
        let other = Journal::open(&other_directory.0).unwrap();
        assert_ne!(fingerprint, other.fingerprint(&spec).unwrap());
        assert!(directory.stored().is_empty());
    }

    #[tokio::test]
    async fn acknowledged_intents_survive_reopen_without_becoming_success() {
        let directory = TestDirectory::new();
        let journal = Journal::open(&directory.0).unwrap();
        journal.append(record(1)).await.unwrap();
        drop(journal);
        let journal = Journal::open(&directory.0).unwrap();
        for lookup in [
            Lookup::Run("run-1".into()),
            Lookup::Key(record(1).run_key_hash),
        ] {
            let found = journal.find(lookup).await.unwrap().unwrap();
            assert_eq!(found.event, "step_dispatch_intent");
            assert_eq!(found.report["status"], "running");
        }
        assert_eq!(revision_of(&journal, "run-2").await, None);
        assert!(journal.notices().is_empty());
        assert_eq!(
            fs::metadata(&directory.0).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for name in [KEY_FILE, JOURNAL_FILE, LOCK_FILE] {
            assert_eq!(
                fs::metadata(directory.0.join(name))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn abandoning_an_acknowledgement_does_not_cancel_the_durable_record() {
        let directory = TestDirectory::new();
        let journal = Journal::open(&directory.0).unwrap();
        let record = record(1);
        let mut bytes = serde_json::to_vec(&record).unwrap();
        bytes.push(b'\n');
        let (ack, result) = oneshot::channel();
        assert!(
            journal
                .0
                .sender
                .as_ref()
                .unwrap()
                .try_send(Request::Append { record, bytes, ack })
                .is_ok()
        );
        drop(result);
        drop(journal);
        let history = directory.stored();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].event, "step_dispatch_intent");
    }

    #[test]
    fn a_namespace_has_one_owner_until_all_handles_close() {
        let directory = TestDirectory::new();
        let journal = Journal::open(&directory.0).unwrap();
        let clone = journal.clone();
        let refused = || match Journal::open(&directory.0) {
            Ok(_) => panic!("a live owner must keep the namespace"),
            Err(error) => error.to_string(),
        };
        let owner = format!("process {}", std::process::id());
        let path = directory.0.join(LOCK_FILE).display().to_string();
        for _ in 0..2 {
            let message = refused();
            assert!(message.contains(&owner), "{message}");
            assert!(message.contains(&path), "{message}");
        }
        drop(journal);
        assert!(refused().contains(&owner));
        drop(clone);
        assert!(Journal::open(&directory.0).is_ok());
    }

    #[test]
    fn waiting_for_a_lock_reports_whether_it_was_taken() {
        let directory = TestDirectory::new();
        fs::create_dir(&directory.0).unwrap();
        let path = directory.0.join(LOCK_FILE);
        let holder = private_file(&path).unwrap();
        assert!(lock_within(&holder, Duration::ZERO).unwrap());
        let waiter = private_file(&path).unwrap();
        assert!(!lock_within(&waiter, Duration::ZERO).unwrap());
        assert!(!lock_within(&waiter, Duration::from_millis(20)).unwrap());
        drop(holder);
        assert!(lock_within(&waiter, OWNER_WAIT).unwrap());
    }

    #[test]
    fn a_child_that_has_not_reached_exec_only_delays_the_next_owner() {
        use std::os::unix::process::CommandExt;
        let directory = TestDirectory::new();
        let journal = Journal::open(&directory.0).unwrap();
        let (mut forked, signal) = std::io::pipe().unwrap();
        let child = std::thread::spawn(move || {
            let mut command = std::process::Command::new("true");
            // SAFETY: only write and nanosleep run between fork and exec. The
            // child holds a copy of the journal lock until it reaches exec.
            unsafe {
                command.pre_exec(move || {
                    (&signal).write_all(b"x")?;
                    std::thread::sleep(Duration::from_millis(100));
                    Ok(())
                });
            }
            command.status()
        });
        forked.read_exact(&mut [0]).unwrap();
        drop(journal);
        assert!(Journal::open(&directory.0).is_ok());
        assert!(child.join().unwrap().unwrap().success());
    }

    #[tokio::test]
    async fn corrupt_and_partial_tails_are_never_repaired_silently() {
        for tail in [b"{\"runId\":".as_slice(), b"broken\n", b"{}\n"] {
            let directory = TestDirectory::new();
            let path = directory.0.join(JOURNAL_FILE);
            let journal = Journal::open(&directory.0).unwrap();
            journal.append(record(1)).await.unwrap();
            drop(journal);
            private_file(&path).unwrap().write_all(tail).unwrap();
            let damaged = fs::read(&path).unwrap();

            let journal = Journal::open(&directory.0).unwrap();
            assert_eq!(revision_of(&journal, "run-1").await, Some(1));
            let [aside] = directory.set_aside().try_into().unwrap();
            assert_eq!(fs::read(&aside).unwrap(), tail, "nothing may be lost");
            let notices = journal.notices();
            assert_eq!(notices.len(), 1);
            assert!(notices[0].contains(&*aside.to_string_lossy()));
            assert!(notices[0].starts_with(&format!("{} bytes of ", tail.len())));
            journal.append(record(2)).await.unwrap();
            drop(journal);
            assert_eq!(directory.stored().len(), 2);
            assert!(Journal::open(&directory.0).unwrap().notices().is_empty());

            // A crash between the copy and the truncation repeats both.
            fs::write(&path, &damaged).unwrap();
            let journal = Journal::open(&directory.0).unwrap();
            assert_eq!(journal.notices().len(), 1);
            assert_eq!(directory.set_aside(), [aside]);
            assert_eq!(directory.stored().len(), 1);
        }
    }

    #[tokio::test]
    async fn damage_between_records_costs_only_the_damaged_lines() {
        let line = |run_id: &str, revision| {
            let mut line = serde_json::to_vec(&record_of(run_id, revision)).unwrap();
            line.push(b'\n');
            line
        };
        let options = JournalOptions {
            max_record_bytes: 1024,
            ..Default::default()
        };
        let mut damaged = line("run-2", 1);
        damaged[0] = b'?';
        // Read in parts, the end of this line would look like a record.
        let too_long = [vec![b'x'; 1024], line("run-3", 1)].concat();
        let kept = [line("run-1", 1), line("run-2", 2), line("run-1", 2)];
        let interrupted = b"{\"runId\":".to_vec();
        let before = [
            &kept[0],
            &damaged,
            &kept[1],
            &too_long,
            &kept[2],
            &interrupted,
        ];
        let before = before.map(Vec::as_slice).concat();
        let unreadable = [damaged, too_long, interrupted].concat();

        let directory = TestDirectory::new();
        drop(Journal::open(&directory.0).unwrap());
        let path = directory.0.join(JOURNAL_FILE);
        // The second round is what a crash right after the copy leaves behind.
        for _ in 0..2 {
            fs::write(&path, &before).unwrap();
            let journal = Journal::open_with_options(&directory.0, options).unwrap();
            for (run, revision) in [("run-1", Some(2)), ("run-2", Some(2)), ("run-3", None)] {
                assert_eq!(revision_of(&journal, run).await, revision, "{run}");
            }
            let [aside] = directory.set_aside().try_into().unwrap();
            assert_eq!(fs::read(&aside).unwrap(), unreadable);
            assert_eq!(fs::read(&path).unwrap(), kept.concat());
            let [notice] = journal.notices().try_into().unwrap();
            assert!(notice.starts_with(&format!("{} bytes of ", unreadable.len())));
            assert!(notice.contains(&*aside.to_string_lossy()), "{notice}");
            assert!(notice.contains("other 3 records"), "{notice}");
            journal.append(record_of("run-2", 3)).await.unwrap();
            assert_eq!(revision_of(&journal, "run-2").await, Some(3));
            drop(journal);
            assert_eq!(directory.stored().len(), 4);
            assert!(Journal::open(&directory.0).unwrap().notices().is_empty());
        }
    }

    #[tokio::test]
    async fn missing_key_never_resets_existing_deduplication_identity() {
        let directory = TestDirectory::new();
        let journal = Journal::open(&directory.0).unwrap();
        journal.append(record(1)).await.unwrap();
        drop(journal);
        let key = directory.0.join(KEY_FILE);
        fs::remove_file(&key).unwrap();
        let Err(error) = Journal::open(&directory.0) else {
            panic!("history without its key must stay closed");
        };
        assert_eq!(error.code(), "journal_corrupt");
        assert!(error.message().contains(&*key.to_string_lossy()));
        assert!(!key.exists());
    }

    #[test]
    fn a_key_cut_short_before_any_history_is_replaced() {
        let directory = TestDirectory::new();
        private_directory(&directory.0).unwrap();
        let mut key = private_file(&directory.0.join(KEY_FILE)).unwrap();
        key.write_all(b"cut").unwrap();
        let journal = Journal::open(&directory.0).unwrap();
        let fingerprint = journal.fingerprint(&json!({})).unwrap();
        drop(journal);
        let journal = Journal::open(&directory.0).unwrap();
        assert_eq!(journal.fingerprint(&json!({})).unwrap(), fingerprint);
    }

    #[tokio::test]
    async fn faulted_writes_fail_closed_for_the_lifetime_of_the_writer() {
        for fault in [1, 2, 3] {
            let directory = TestDirectory::new();
            let journal = Journal::open(&directory.0).unwrap();
            journal.append(record(1)).await.unwrap();
            assert!(!journal.has_failed());
            journal.inject_faults([fault]);
            let error = journal.append(record(2)).await.unwrap_err();
            let path = directory.0.join(JOURNAL_FILE);
            assert!(error.message().contains(&*path.to_string_lossy()));
            assert!(journal.has_failed());
            assert!(journal.append(record(3)).await.is_err());
            assert_eq!(revision_of(&journal, "run-1").await, Some(1), "readable");
            // Whoever still holds the failed journal does not keep it closed.
            let failed = journal;
            let journal = Journal::open(&directory.0).unwrap();
            drop(failed);
            // Only a write that reached the file whole counts, synced or not.
            let stored = if fault == 3 { 2 } else { 1 };
            assert_eq!(directory.stored().len(), stored);
            assert_eq!(journal.notices().len(), usize::from(fault == 2));
            journal.append(record(3)).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_full_journal_keeps_the_newest_record_of_each_run() {
        let directory = TestDirectory::new();
        let journal = limited(&directory, 6);
        for revision in 1..=4 {
            journal.append(record(revision)).await.unwrap();
        }
        journal.append(record_of("run-2", 1)).await.unwrap();
        journal.append(record(5)).await.unwrap();
        assert!(journal.notices().is_empty());
        let full = fs::read(directory.0.join(JOURNAL_FILE)).unwrap();
        // Left behind by a crash during an earlier attempt.
        fs::write(directory.0.join("events.old.jsonl"), b"stale").unwrap();
        let mut temporary = private_file(&directory.0.join("events.tmp")).unwrap();
        temporary.write_all(b"stale").unwrap();

        journal.append(record(6)).await.unwrap();
        assert_eq!(revision_of(&journal, "run-1").await, Some(6));
        assert_eq!(revision_of(&journal, "run-2").await, Some(1));
        let archive = directory.0.join(ARCHIVE_FILE);
        assert_eq!(fs::read(&archive).unwrap(), full);
        let notices = journal.notices();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains(&*archive.to_string_lossy()));
        assert!(!notices[0].contains("only in the copy"), "{notices:?}");
        assert!(journal.append(record(6)).await.is_err(), "still in order");
        drop(journal);
        let kept: Vec<_> = directory
            .stored()
            .into_iter()
            .map(|record| (record.run_id, record.revision))
            .collect();
        assert_eq!(
            kept,
            [
                ("run-2".to_string(), 1),
                ("run-1".to_string(), 5),
                ("run-1".to_string(), 6)
            ]
        );
    }

    #[tokio::test]
    async fn runs_that_leave_a_full_journal_stay_in_its_copy_and_are_counted() {
        let directory = TestDirectory::new();
        let journal = limited(&directory, 4);
        for run in ["a", "b", "c", "d", "e"] {
            journal.append(record_of(run, 1)).await.unwrap();
        }
        let notices = journal.notices();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("2 older runs are only in the copy"));
        for (run, stored) in [("a", None), ("b", None), ("c", Some(1)), ("e", Some(1))] {
            assert_eq!(revision_of(&journal, run).await, stored, "{run}");
        }
        drop(journal);
        assert_eq!(directory.records(ARCHIVE_FILE).len(), 4);
        assert_eq!(directory.stored().len(), 3);
    }

    #[tokio::test]
    async fn a_journal_over_its_limit_opens_and_shrinks_with_the_next_record() {
        let directory = TestDirectory::new();
        let journal = Journal::open(&directory.0).unwrap();
        for revision in 1..=9 {
            journal.append(record(revision)).await.unwrap();
        }
        drop(journal);
        let journal = limited(&directory, 4);
        assert_eq!(revision_of(&journal, "run-1").await, Some(9));
        journal.append(record(10)).await.unwrap();
        drop(journal);
        assert_eq!(directory.records(ARCHIVE_FILE).len(), 9);
        assert_eq!(directory.stored().len(), 2);
    }

    #[tokio::test]
    async fn a_record_larger_than_the_whole_journal_is_refused() {
        let directory = TestDirectory::new();
        let options = JournalOptions {
            max_bytes: 10,
            ..Default::default()
        };
        let journal = Journal::open_with_options(&directory.0, options).unwrap();
        assert!(journal.append(record(1)).await.is_err());
        assert!(directory.stored().is_empty());
    }

    #[tokio::test]
    async fn oversized_records_are_rejected_before_entering_the_writer() {
        let directory = TestDirectory::new();
        let options = JournalOptions {
            max_record_bytes: 1024,
            ..Default::default()
        };
        let journal = Journal::open_with_options(&directory.0, options).unwrap();
        let mut oversized = record(1);
        oversized.report["diagnostic"] = json!("x".repeat(4096));
        assert!(journal.append(oversized).await.is_err());
        assert!(directory.stored().is_empty());
        assert!(!journal.has_failed());
        journal.append(record(1)).await.unwrap();
        drop(journal);
        assert_eq!(directory.stored().len(), 1);
    }

    #[tokio::test]
    async fn valid_json_without_a_final_newline_is_an_incomplete_commit() {
        let directory = TestDirectory::new();
        let journal = Journal::open(&directory.0).unwrap();
        journal.append(record(1)).await.unwrap();
        journal.append(record(2)).await.unwrap();
        drop(journal);
        let path = directory.0.join(JOURNAL_FILE);
        let mut bytes = fs::read(&path).unwrap();
        assert_eq!(bytes.pop(), Some(b'\n'));
        fs::write(path, bytes).unwrap();
        let journal = Journal::open(&directory.0).unwrap();
        assert_eq!(revision_of(&journal, "run-1").await, Some(1));
        assert_eq!(journal.notices().len(), 1);
        assert_eq!(directory.set_aside().len(), 1);
    }

    #[tokio::test]
    async fn stale_revisions_and_changed_identity_are_rejected() {
        let directory = TestDirectory::new();
        let journal = Journal::open(&directory.0).unwrap();
        journal.append(record(1)).await.unwrap();
        assert!(journal.append(record(1)).await.is_err());
        let mut changed = record(2);
        changed.spec_hash = "d".repeat(64);
        assert!(journal.append(changed).await.is_err());
        assert!(!journal.has_failed(), "nothing was written");
        journal.append(record(2)).await.unwrap();
        drop(journal);
        assert_eq!(directory.stored().len(), 2);
    }

    #[test]
    fn public_directories_and_symlink_files_are_rejected() {
        let directory = TestDirectory::new();
        fs::create_dir(&directory.0).unwrap();
        fs::set_permissions(&directory.0, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Journal::open(&directory.0).is_err());
        fs::set_permissions(&directory.0, fs::Permissions::from_mode(0o700)).unwrap();
        let external = TestDirectory::new();
        fs::create_dir(&external.0).unwrap();
        let file = external.0.join("external");
        fs::write(&file, b"unchanged").unwrap();
        symlink(&file, directory.0.join(JOURNAL_FILE)).unwrap();
        assert!(Journal::open(&directory.0).is_err());
        assert_eq!(fs::read(file).unwrap(), b"unchanged");
    }
}
