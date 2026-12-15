//! [`FileRunStore`]: local run state as files under
//! `<workspace>/.ferrous/state/` (spec 08, "Persistence"; D10).
//!
//! Layout:
//!
//! ```text
//! .ferrous/state/
//!   .gitignore              "*": state is never committed
//!   workspace.lock          short workspace lock (the contract's RunLock)
//!   runs/<run-id>/
//!     owner.lock            exclusive OS lock held by the owner for its life;
//!                           its content is the owner record (informative)
//!     run.json              latest ferrous.run-result/v1 snapshot (temp
//!                           file + rename; a terminal snapshot is also
//!                           synced: file fsync, rename, directory fsync)
//!     events.jsonl          append-only ferrous.run-event/v1 lines
//!     cancel                cancel request marker
//!     logs/<job>-<attempt>-<step>/{stdout,stderr}.<offset>
//!                           bounded log segments (see `run_logs`)
//! ```
//!
//! Locks are OS file locks (`flock` on Unix, `LockFileEx` on Windows): the
//! kernel releases them when the owning process dies, which is how a reader
//! tells an interrupted run (lock free) from a running one (lock held).
//! Readers only probe the owner lock of non-terminal runs and never hold it.
//!
//! Every operation runs on Tokio's blocking pool, never on a runtime thread.

use super::run_logs::{read_slice, SegmentWriter};
use crate::domain::execution::store::{
    EventPage, LogKey, LogSlice, LogSliceRequest, RunReference, RunStoreError, StoredRun,
    DEFAULT_RETENTION, MAX_EVENT_PAGE,
};
use crate::domain::execution::{
    OutputLimits, Run, RunEventRecord, RunId, RunRepository, RunWriter,
};
use async_trait::async_trait;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

const STATE_DIR: &str = ".ferrous/state";
const RUNS_DIR: &str = "runs";
const WORKSPACE_LOCK: &str = "workspace.lock";
const OWNER_LOCK: &str = "owner.lock";
const SNAPSHOT: &str = "run.json";
const SNAPSHOT_TMP: &str = "run.json.tmp";
const EVENTS: &str = "events.jsonl";
const CANCEL: &str = "cancel";
const CANCEL_TMP: &str = "cancel.tmp";
const LOGS: &str = "logs";

/// Run state stored as files in a workspace. Cheap to clone.
#[derive(Debug, Clone)]
pub struct FileRunStore {
    inner: Arc<StoreInner>,
}

#[derive(Debug)]
struct StoreInner {
    state_dir: PathBuf,
    runs_dir: PathBuf,
    retention: usize,
}

impl FileRunStore {
    /// The store of the workspace at `workspace_root` (already resolved to
    /// its canonical path by the caller). Nothing is created until the first
    /// run.
    pub fn new(workspace_root: impl AsRef<Path>) -> Self {
        let state_dir = workspace_root.as_ref().join(STATE_DIR);
        Self {
            inner: Arc::new(StoreInner {
                runs_dir: state_dir.join(RUNS_DIR),
                state_dir,
                retention: DEFAULT_RETENTION,
            }),
        }
    }

    /// Keep at most `runs` runs (at least 1; non-terminal runs are never
    /// pruned).
    #[must_use]
    pub fn with_retention(self, runs: usize) -> Self {
        Self {
            inner: Arc::new(StoreInner {
                state_dir: self.inner.state_dir.clone(),
                runs_dir: self.inner.runs_dir.clone(),
                retention: runs.max(1),
            }),
        }
    }

    /// `<workspace>/.ferrous/state`.
    pub fn state_dir(&self) -> &Path {
        &self.inner.state_dir
    }

    /// The directory of one run.
    pub fn run_dir(&self, id: RunId) -> PathBuf {
        self.inner.run_dir(id)
    }

    async fn blocking<T, F>(&self, operation: F) -> Result<T, RunStoreError>
    where
        T: Send + 'static,
        F: FnOnce(&StoreInner) -> Result<T, RunStoreError> + Send + 'static,
    {
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || operation(&inner))
            .await
            .map_err(|e| RunStoreError::io("run state task", e))?
    }
}

fn io(context: impl Into<String>, path: &Path) -> impl FnOnce(std::io::Error) -> RunStoreError {
    let context = format!("{} {}", context.into(), path.display());
    move |e| RunStoreError::io(context, e)
}

/// Write `bytes` to `path` durably: [`replace_atomically`] with an `fsync`
/// of the file before the rename and of the directory after it (Unix), so
/// that even a power loss leaves either the old or the new content.
fn write_atomically(path: &Path, tmp: &Path, bytes: &[u8]) -> Result<(), RunStoreError> {
    replace_atomically(path, tmp, bytes, true)
}

/// Write `bytes` to a temporary file in the same directory and rename it
/// over `path`: readers and a crashed process never see a partial file.
/// With `durable`, the file is synced before the rename and the directory
/// after it.
///
/// Intermediate run snapshots are not synced: a process crash (the case
/// recovery handles) loses nothing that reached the page cache, and an
/// `fsync` per transition would stall output capture on slow disks
/// (`F_FULLFSYNC` on macOS). Terminal snapshots, markers and the
/// `.gitignore` are durable.
fn replace_atomically(
    path: &Path,
    tmp: &Path,
    bytes: &[u8],
    durable: bool,
) -> Result<(), RunStoreError> {
    let mut file = File::create(tmp).map_err(io("create", tmp))?;
    file.write_all(bytes).map_err(io("write", tmp))?;
    if durable {
        file.sync_all().map_err(io("sync", tmp))?;
    }
    drop(file);
    fs::rename(tmp, path).map_err(io("replace", path))?;
    if durable {
        sync_dir(path.parent().unwrap_or(Path::new(".")))?;
    }
    Ok(())
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> Result<(), RunStoreError> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(io("sync directory", dir))
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> Result<(), RunStoreError> {
    // Windows cannot open a directory as a file; NTFS renames are
    // journaled. (Windows execution is deferred, D11.)
    Ok(())
}

/// Try to take an exclusive lock on `file` without waiting: `Ok(true)` when
/// taken.
fn try_lock(file: &File, path: &Path) -> Result<bool, RunStoreError> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => {
            Err(RunStoreError::io(format!("lock {}", path.display()), e))
        }
    }
}

fn open_lock_file(path: &Path, create: bool) -> Result<Option<File>, RunStoreError> {
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .open(path)
    {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(RunStoreError::io(format!("open {}", path.display()), e)),
    }
}

impl StoreInner {
    fn run_dir(&self, id: RunId) -> PathBuf {
        self.runs_dir.join(id.to_string())
    }

    /// Create the state directories (idempotent and safe to race).
    fn ensure_dirs(&self) -> Result<(), RunStoreError> {
        fs::create_dir_all(&self.runs_dir).map_err(io("create", &self.runs_dir))
    }

    /// Write the state directory's `.gitignore`; called under the workspace
    /// lock.
    fn ensure_gitignore(&self) -> Result<(), RunStoreError> {
        let ignore = self.state_dir.join(".gitignore");
        if ignore.exists() {
            return Ok(());
        }
        write_atomically(&ignore, &self.state_dir.join(".gitignore.tmp"), b"*\n")
    }

    /// The snapshot of the run in `dir`, `None` when it has none.
    fn read_snapshot(dir: &Path) -> Result<Option<Run>, RunStoreError> {
        let path = dir.join(SNAPSHOT);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(RunStoreError::io(format!("read {}", path.display()), e)),
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| RunStoreError::Corrupt(format!("{}: {e}", path.display())))
    }

    /// Whether a process holds the owner lock of the run in `dir`. Probing
    /// takes the lock for an instant when it is free.
    fn owner_alive(dir: &Path) -> Result<bool, RunStoreError> {
        let path = dir.join(OWNER_LOCK);
        match open_lock_file(&path, false)? {
            None => Ok(false),
            Some(file) => Ok(!try_lock(&file, &path)?),
        }
    }

    fn stored(dir: &Path, run: Run) -> Result<StoredRun, RunStoreError> {
        let owner_alive = !run.status().is_terminal() && Self::owner_alive(dir)?;
        Ok(StoredRun { run, owner_alive })
    }

    fn load(&self, id: RunId) -> Result<StoredRun, RunStoreError> {
        let dir = self.run_dir(id);
        let run =
            Self::read_snapshot(&dir)?.ok_or_else(|| RunStoreError::NotFound(id.to_string()))?;
        Self::stored(&dir, run)
    }

    /// Every run directory name that parses as a run ID.
    fn run_ids(&self) -> Result<Vec<RunId>, RunStoreError> {
        let entries = match fs::read_dir(&self.runs_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(RunStoreError::io(
                    format!("list {}", self.runs_dir.display()),
                    e,
                ))
            }
        };
        let mut ids = Vec::new();
        for entry in entries {
            let entry = entry.map_err(io("list", &self.runs_dir))?;
            if let Some(id) = entry.file_name().to_str().and_then(RunId::parse) {
                ids.push(id);
            }
        }
        Ok(ids)
    }

    /// Every run with a readable snapshot, newest first. Unreadable
    /// snapshots are skipped with a warning (a corrupt run must not hide the
    /// others).
    fn list(&self) -> Result<Vec<StoredRun>, RunStoreError> {
        let mut runs = Vec::new();
        for id in self.run_ids()? {
            let dir = self.run_dir(id);
            match Self::read_snapshot(&dir) {
                Ok(Some(run)) => runs.push(Self::stored(&dir, run)?),
                Ok(None) => {}
                Err(RunStoreError::Corrupt(reason)) => {
                    tracing::warn!(%reason, "skipping an unreadable run snapshot");
                }
                Err(e) => return Err(e),
            }
        }
        runs.sort_by(|a, b| {
            b.run
                .created_at()
                .cmp(&a.run.created_at())
                .then_with(|| b.run.run_id().cmp(&a.run.run_id()))
        });
        Ok(runs)
    }

    fn resolve(&self, reference: &str) -> Result<RunId, RunStoreError> {
        match RunReference::parse(reference)? {
            RunReference::Latest => self
                .list()?
                .first()
                .map(|r| r.run.run_id())
                .ok_or_else(|| RunStoreError::NotFound(reference.to_string())),
            RunReference::Id(id) => {
                if self.run_dir(id).join(SNAPSHOT).exists() {
                    Ok(id)
                } else {
                    Err(RunStoreError::NotFound(reference.to_string()))
                }
            }
            RunReference::Prefix(prefix) => {
                let mut matches = self.run_ids()?.into_iter().filter(|id| {
                    id.to_string().starts_with(&prefix) && self.run_dir(*id).join(SNAPSHOT).exists()
                });
                match (matches.next(), matches.next()) {
                    (Some(id), None) => Ok(id),
                    (Some(_), Some(_)) => Err(RunStoreError::Ambiguous(reference.to_string())),
                    (None, _) => Err(RunStoreError::NotFound(reference.to_string())),
                }
            }
        }
    }

    fn create(&self, run: &Run, events: &[RunEventRecord]) -> Result<FileRunWriter, RunStoreError> {
        self.ensure_dirs()?;
        let lock_path = self.state_dir.join(WORKSPACE_LOCK);
        let workspace_lock = open_lock_file(&lock_path, true)?
            .ok_or_else(|| RunStoreError::io(format!("open {}", lock_path.display()), "missing"))?;
        workspace_lock.lock().map_err(io("lock", &lock_path))?;
        self.ensure_gitignore()?;

        // At most one non-terminal run per workspace; directories without a
        // snapshot are allocations whose owner died before the first write.
        let mut runs = Vec::new();
        for id in self.run_ids()? {
            let dir = self.run_dir(id);
            match Self::read_snapshot(&dir) {
                Ok(Some(existing)) => {
                    if !existing.status().is_terminal() {
                        return Err(if Self::owner_alive(&dir)? {
                            RunStoreError::WorkspaceBusy(id)
                        } else {
                            RunStoreError::StaleRun(id)
                        });
                    }
                    runs.push(existing);
                }
                Ok(None) => {
                    if !Self::owner_alive(&dir)? {
                        fs::remove_dir_all(&dir).map_err(io("remove abandoned run", &dir))?;
                    }
                }
                Err(RunStoreError::Corrupt(reason)) => {
                    tracing::warn!(%reason, "ignoring an unreadable run snapshot");
                }
                Err(e) => return Err(e),
            }
        }

        // Retention: the new run counts, so keep `retention - 1` old ones.
        // Pruning happens before allocation so that a failure leaves no
        // half-created run behind.
        runs.sort_by(|a, b| {
            b.created_at()
                .cmp(&a.created_at())
                .then_with(|| b.run_id().cmp(&a.run_id()))
        });
        for old in runs.iter().skip(self.retention.saturating_sub(1)) {
            let dir = self.run_dir(old.run_id());
            fs::remove_dir_all(&dir).map_err(io("prune run", &dir))?;
        }

        let dir = self.run_dir(run.run_id());
        fs::create_dir(&dir).map_err(io("create run directory", &dir))?;
        let owner_path = dir.join(OWNER_LOCK);
        let mut owner = open_lock_file(&owner_path, true)?.ok_or_else(|| {
            RunStoreError::io(format!("open {}", owner_path.display()), "missing")
        })?;
        if !try_lock(&owner, &owner_path)? {
            return Err(RunStoreError::io(
                format!("lock {}", owner_path.display()),
                "the new run's lock is held by another process",
            ));
        }
        let record = serde_json::to_vec(run.owner())
            .map_err(|e| RunStoreError::io("serialize owner record", e))?;
        owner.write_all(&record).map_err(io("write", &owner_path))?;

        let events_path = dir.join(EVENTS);
        let events_file = OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(&events_path)
            .map_err(io("create", &events_path))?;
        let writer = FileRunWriter::new(
            run.run_id(),
            dir,
            run.log_limits(),
            owner,
            events_file,
            0,
            0,
        );
        writer.inner.append(events)?;
        writer.inner.save(run)?;
        drop(workspace_lock);
        Ok(writer)
    }

    fn take_over(&self, id: RunId) -> Result<Option<FileRunWriter>, RunStoreError> {
        let dir = self.run_dir(id);
        let run =
            Self::read_snapshot(&dir)?.ok_or_else(|| RunStoreError::NotFound(id.to_string()))?;
        let owner_path = dir.join(OWNER_LOCK);
        let Some(owner) = open_lock_file(&owner_path, true)? else {
            return Err(RunStoreError::NotFound(id.to_string()));
        };
        if !try_lock(&owner, &owner_path)? {
            return Ok(None);
        }
        let events_path = dir.join(EVENTS);
        let mut events_file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&events_path)
            .map_err(io("open", &events_path))?;
        let (len, last_seq) = repair_events(&mut events_file, &events_path)?;
        Ok(Some(FileRunWriter::new(
            id,
            dir,
            run.log_limits(),
            owner,
            events_file,
            len,
            last_seq,
        )))
    }

    fn read_events(&self, id: RunId, after: u64, limit: usize) -> Result<EventPage, RunStoreError> {
        let dir = self.run_dir(id);
        if !dir.join(SNAPSHOT).exists() {
            return Err(RunStoreError::NotFound(id.to_string()));
        }
        let path = dir.join(EVENTS);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(RunStoreError::io(format!("read {}", path.display()), e)),
        };
        let limit = limit.clamp(1, MAX_EVENT_PAGE);
        let mut events = Vec::new();
        for (line, complete) in event_lines(&bytes) {
            let event: RunEventRecord = match serde_json::from_slice(line) {
                Ok(event) => event,
                // The owner is writing the last line, or died while it did.
                Err(_) if !complete => break,
                Err(e) => return Err(RunStoreError::Corrupt(format!("{}: {e}", path.display()))),
            };
            if !complete {
                break;
            }
            if event.seq > after {
                events.push(event);
                if events.len() == limit {
                    break;
                }
            }
        }
        let next_after = events.last().map_or(after, |e| e.seq);
        Ok(EventPage { events, next_after })
    }

    fn read_log(&self, id: RunId, request: &LogSliceRequest) -> Result<LogSlice, RunStoreError> {
        request.validate()?;
        let dir = self.run_dir(id);
        let run =
            Self::read_snapshot(&dir)?.ok_or_else(|| RunStoreError::NotFound(id.to_string()))?;
        let job = run
            .job(&request.job)
            .ok_or_else(|| RunStoreError::NotFound(format!("job '{}' of run {id}", request.job)))?;
        let step = job
            .attempt(request.attempt)
            .and_then(|a| a.steps.get(request.step))
            .ok_or_else(|| {
                RunStoreError::NotFound(format!(
                    "step {} of attempt {} of job '{}' in run {id}",
                    request.step, request.attempt, request.job
                ))
            })?;
        let finished = step.status.is_terminal() || run.status().is_terminal();
        let key = LogKey {
            job: job.key,
            attempt: request.attempt,
            step: request.step,
            stream: request.stream,
        };
        read_slice(
            &log_dir(&dir, key),
            request.stream,
            run.log_limits(),
            request.range,
            finished,
        )
    }

    fn request_cancel(&self, id: RunId) -> Result<(), RunStoreError> {
        let dir = self.run_dir(id);
        if !dir.join(SNAPSHOT).exists() {
            return Err(RunStoreError::NotFound(id.to_string()));
        }
        let marker = dir.join(CANCEL);
        if marker.exists() {
            return Ok(());
        }
        let at = chrono::Utc::now().to_rfc3339();
        write_atomically(&marker, &dir.join(CANCEL_TMP), at.as_bytes())
    }
}

fn log_dir(run_dir: &Path, key: LogKey) -> PathBuf {
    run_dir
        .join(LOGS)
        .join(format!("{}-{}-{}", key.job.0, key.attempt, key.step))
}

/// Split the event log into lines, each with whether it ends in `\n`.
fn event_lines(bytes: &[u8]) -> impl Iterator<Item = (&[u8], bool)> {
    let mut rest = bytes;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        if let Some(end) = rest.iter().position(|b| *b == b'\n') {
            let line = &rest[..end];
            rest = &rest[end + 1..];
            Some((line, true))
        } else {
            let line = rest;
            rest = &[];
            Some((line, false))
        }
    })
}

/// Remove a torn last line (one the previous owner did not finish), and
/// return the remaining length and the last `seq`.
fn repair_events(file: &mut File, path: &Path) -> Result<(u64, u64), RunStoreError> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(io("read", path))?;
    let complete = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    if complete < bytes.len() {
        file.set_len(complete as u64)
            .map_err(io("truncate torn line of", path))?;
        file.sync_all().map_err(io("sync", path))?;
    }
    let mut last_seq = 0;
    for (line, _) in event_lines(&bytes[..complete]) {
        let event: RunEventRecord = serde_json::from_slice(line)
            .map_err(|e| RunStoreError::Corrupt(format!("{}: {e}", path.display())))?;
        last_seq = event.seq;
    }
    Ok((complete as u64, last_seq))
}

#[async_trait]
impl RunRepository for FileRunStore {
    async fn create(
        &self,
        run: &Run,
        events: &[RunEventRecord],
    ) -> Result<Box<dyn RunWriter>, RunStoreError> {
        let run = run.clone();
        let events = events.to_vec();
        let writer = self.blocking(move |s| s.create(&run, &events)).await?;
        Ok(Box::new(writer))
    }

    async fn load(&self, id: RunId) -> Result<StoredRun, RunStoreError> {
        self.blocking(move |s| s.load(id)).await
    }

    async fn list(&self) -> Result<Vec<StoredRun>, RunStoreError> {
        self.blocking(StoreInner::list).await
    }

    async fn resolve(&self, reference: &str) -> Result<RunId, RunStoreError> {
        let reference = reference.to_string();
        self.blocking(move |s| s.resolve(&reference)).await
    }

    async fn take_over(&self, id: RunId) -> Result<Option<Box<dyn RunWriter>>, RunStoreError> {
        let writer = self.blocking(move |s| s.take_over(id)).await?;
        Ok(writer.map(|w| Box::new(w) as Box<dyn RunWriter>))
    }

    async fn read_events(
        &self,
        id: RunId,
        after: u64,
        limit: usize,
    ) -> Result<EventPage, RunStoreError> {
        self.blocking(move |s| s.read_events(id, after, limit))
            .await
    }

    async fn read_log(
        &self,
        id: RunId,
        request: &LogSliceRequest,
    ) -> Result<LogSlice, RunStoreError> {
        let request = request.clone();
        self.blocking(move |s| s.read_log(id, &request)).await
    }

    async fn request_cancel(&self, id: RunId) -> Result<(), RunStoreError> {
        self.blocking(move |s| s.request_cancel(id)).await
    }
}

/// The owner's handle on one run in a [`FileRunStore`].
#[derive(Debug)]
pub struct FileRunWriter {
    run_id: RunId,
    inner: Arc<WriterInner>,
}

#[derive(Debug)]
struct WriterInner {
    run_id: RunId,
    dir: PathBuf,
    limits: OutputLimits,
    /// The held owner lock; `None` once released.
    owner: Mutex<Option<File>>,
    events: Mutex<EventLog>,
    logs: Mutex<HashMap<LogKey, SegmentWriter>>,
    last_seq: AtomicU64,
}

#[derive(Debug)]
struct EventLog {
    file: File,
    len: u64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Every critical section leaves its state consistent before any call
    // that can panic, so a poisoned lock's data is still usable.
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl FileRunWriter {
    fn new(
        run_id: RunId,
        dir: PathBuf,
        limits: OutputLimits,
        owner: File,
        events: File,
        events_len: u64,
        last_seq: u64,
    ) -> Self {
        Self {
            run_id,
            inner: Arc::new(WriterInner {
                run_id,
                dir,
                limits,
                owner: Mutex::new(Some(owner)),
                events: Mutex::new(EventLog {
                    file: events,
                    len: events_len,
                }),
                logs: Mutex::new(HashMap::new()),
                last_seq: AtomicU64::new(last_seq),
            }),
        }
    }

    async fn blocking<T, F>(&self, operation: F) -> Result<T, RunStoreError>
    where
        T: Send + 'static,
        F: FnOnce(&WriterInner) -> Result<T, RunStoreError> + Send + 'static,
    {
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || operation(&inner))
            .await
            .map_err(|e| RunStoreError::io("run state task", e))?
    }
}

impl WriterInner {
    fn ensure_owner(&self) -> Result<(), RunStoreError> {
        if lock(&self.owner).is_some() {
            Ok(())
        } else {
            Err(RunStoreError::io(
                format!("write run {}", self.run_id),
                "the run's writer was released",
            ))
        }
    }

    fn append(&self, events: &[RunEventRecord]) -> Result<(), RunStoreError> {
        self.ensure_owner()?;
        if events.is_empty() {
            return Ok(());
        }
        let mut log = lock(&self.events);
        let mut expected = self.last_seq.load(Ordering::SeqCst) + 1;
        let mut buffer = Vec::new();
        for event in events {
            if event.seq != expected || event.run_id != self.run_id {
                return Err(RunStoreError::io(
                    format!("append events of run {}", self.run_id),
                    format!("event seq {} does not follow {}", event.seq, expected - 1),
                ));
            }
            expected += 1;
            serde_json::to_writer(&mut buffer, event)
                .map_err(|e| RunStoreError::io("serialize event", e))?;
            buffer.push(b'\n');
        }
        let path = self.dir.join(EVENTS);
        if let Err(error) = log.file.write_all(&buffer) {
            // Remove whatever part of the batch reached the file, so that a
            // retry continues a clean log.
            let _ = log.file.set_len(log.len);
            return Err(RunStoreError::io(
                format!("append to {}", path.display()),
                error,
            ));
        }
        log.len += buffer.len() as u64;
        self.last_seq.store(expected - 1, Ordering::SeqCst);
        Ok(())
    }

    fn save(&self, run: &Run) -> Result<(), RunStoreError> {
        self.ensure_owner()?;
        let bytes = serde_json::to_vec_pretty(run)
            .map_err(|e| RunStoreError::io("serialize run snapshot", e))?;
        replace_atomically(
            &self.dir.join(SNAPSHOT),
            &self.dir.join(SNAPSHOT_TMP),
            &bytes,
            run.status().is_terminal(),
        )
    }

    fn write_log(&self, key: LogKey, data: &[u8]) -> Result<(), RunStoreError> {
        self.ensure_owner()?;
        let mut logs = lock(&self.logs);
        let writer = logs.entry(key).or_insert_with(|| {
            SegmentWriter::new(log_dir(&self.dir, key), key.stream, self.limits)
        });
        writer.write(data)
    }

    fn release(&self) -> Result<(), RunStoreError> {
        let mut owner = lock(&self.owner);
        if owner.is_none() {
            return Ok(());
        }
        lock(&self.logs).clear();
        let path = self.dir.join(EVENTS);
        let synced = lock(&self.events)
            .file
            .sync_all()
            .map_err(io("sync", &path));
        // Closing the file releases the lock, even when the sync failed.
        *owner = None;
        synced
    }
}

#[async_trait]
impl RunWriter for FileRunWriter {
    fn run_id(&self) -> RunId {
        self.run_id
    }

    fn last_seq(&self) -> u64 {
        self.inner.last_seq.load(Ordering::SeqCst)
    }

    async fn append_events(&self, events: &[RunEventRecord]) -> Result<(), RunStoreError> {
        let events = events.to_vec();
        self.blocking(move |w| w.append(&events)).await
    }

    async fn save(&self, run: &Run) -> Result<(), RunStoreError> {
        let run = run.clone();
        self.blocking(move |w| w.save(&run)).await
    }

    async fn write_log(&self, key: LogKey, data: &[u8]) -> Result<(), RunStoreError> {
        let data = data.to_vec();
        self.blocking(move |w| w.write_log(key, &data)).await
    }

    async fn cancel_requested(&self) -> Result<bool, RunStoreError> {
        self.blocking(|w| {
            let marker = w.dir.join(CANCEL);
            marker
                .try_exists()
                .map_err(io("check cancel marker", &marker))
        })
        .await
    }

    async fn release(&self) -> Result<(), RunStoreError> {
        self.blocking(WriterInner::release).await
    }
}

/// The host name for owner records (best effort; never fails).
pub fn local_host_name() -> String {
    #[cfg(unix)]
    {
        let mut buffer = [0u8; 256];
        // SAFETY: `gethostname` writes at most `buffer.len()` bytes into the
        // valid, writable buffer it is given.
        let result = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
        if result == 0 {
            let end = buffer.iter().position(|b| *b == 0).unwrap_or(buffer.len());
            if let Ok(name) = std::str::from_utf8(&buffer[..end]) {
                if !name.is_empty() {
                    return name.to_string();
                }
            }
        }
    }
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown".to_string())
}
