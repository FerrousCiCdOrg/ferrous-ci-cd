//! Run state use cases (spec 08, "Client contract"; #100): start a recorded
//! run, and get, list, read events, read a log slice, and cancel, from any
//! process, without a server.
//!
//! A run is started in two steps so that a client receives the run ID before
//! any job starts: [`RunStateService::begin`] allocates and persists the run
//! (queued) under the workspace lock and returns an [`ActiveRun`];
//! [`ActiveRun::execute`] drives the coordinator with a [`RunRecorder`] as
//! its observer and output sink and returns the final [`Run`].
//!
//! Every read recovers a run whose owner is gone (spec 08, "Interruption and
//! recovery"): the reader takes the owner lock, marks the run `interrupted`
//! and appends the matching events. Recovery never signals recorded process
//! groups; it lists them under `possibly_orphaned`.

use super::local_run::{CoordinatorSettings, LocalRunCoordinator};
use super::run_recorder::{
    attach_excerpts, redact_events, redact_run, RedactingSink, RedactingWriter, RunRecorder,
};
use crate::domain::execution::run::PendingEvent;
use crate::domain::execution::store::{
    EventPage, LogSlice, LogSliceRequest, RunStoreError, MAX_EVENT_PAGE,
};
use crate::domain::execution::{
    Caller, CancellationToken, CommandRunner, DefinitionIdentity, ExecutionPlan, NewRun,
    OwnerRecord, PreflightRejection, Redactor, Run, RunEventRecord, RunId, RunRepository, RunState,
    RunStatus, RunWriter, WorkspaceInspectionError, WorkspaceInspector,
};
use chrono::Utc;
use std::sync::Arc;
use std::time::Duration;

/// How often the owner checks for a cancel request recorded by another
/// process (spec 08: observed within 1 second).
pub const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// A run state use case failed. Every variant maps to a `ferrous.error/v1`
/// code through [`LocalRunError::code`].
#[derive(Debug, Clone, thiserror::Error)]
pub enum LocalRunError {
    /// Reading or writing run state failed, or the request named no run.
    #[error(transparent)]
    Store(#[from] RunStoreError),
    /// The workspace could not be inspected.
    #[error(transparent)]
    Workspace(#[from] WorkspaceInspectionError),
    /// The run-level checks refused the run before anything was spawned;
    /// the run is recorded with status `error`.
    #[error("run {run_id} refused: {rejection}")]
    Refused {
        /// The recorded run.
        run_id: RunId,
        /// Why.
        rejection: PreflightRejection,
    },
    /// The run's final state could not be persisted (the run is recovered
    /// as `interrupted` by the next reader).
    #[error("run {run_id}: final state not persisted: {error}")]
    FinalStateLost {
        /// The run.
        run_id: RunId,
        /// The store error.
        error: RunStoreError,
    },
}

impl LocalRunError {
    /// The `ferrous.error/v1` code.
    ///
    /// A workspace that cannot be read or resolved (inspection failed, or the
    /// root vanished before the first job) is `state_io`: like a failed state
    /// write, it is a filesystem failure around the run, not a verdict on the
    /// definition (spec 08, "Error document").
    pub fn code(&self) -> &'static str {
        match self {
            Self::Store(error) => error.code(),
            Self::Refused { rejection, .. } => match rejection {
                PreflightRejection::UnsupportedPlatform { .. } => "unsupported_platform",
                PreflightRejection::WorkspaceUnavailable { .. } => "state_io",
                _ => "invalid_definition",
            },
            Self::Workspace(_) | Self::FinalStateLost { .. } => "state_io",
        }
    }

    /// The run concerned, when there is one.
    pub fn run_id(&self) -> Option<RunId> {
        match self {
            Self::Store(RunStoreError::WorkspaceBusy(id) | RunStoreError::StaleRun(id)) => {
                Some(*id)
            }
            Self::Refused { run_id, .. } | Self::FinalStateLost { run_id, .. } => Some(*run_id),
            _ => None,
        }
    }
}

/// What starting a run needs besides the plan.
#[derive(Debug, Clone)]
pub struct StartRun {
    /// The validated plan.
    pub plan: ExecutionPlan,
    /// The starting client.
    pub caller: Caller,
    /// The definition the plan came from.
    pub definition: DefinitionIdentity,
    /// Coordinator settings; the run ID is replaced by the allocated one.
    pub settings: CoordinatorSettings,
    /// The parent of a rerun (#104).
    pub parent_run_id: Option<RunId>,
}

/// Starts recorded runs in one workspace.
#[derive(Clone)]
pub struct RunStateService {
    store: Arc<dyn RunRepository>,
    inspector: Arc<dyn WorkspaceInspector>,
    host: String,
    redactor: Redactor,
}

impl std::fmt::Debug for RunStateService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunStateService")
            .field("host", &self.host)
            .field("redactor", &self.redactor)
            .finish_non_exhaustive()
    }
}

impl RunStateService {
    /// A service over `store` and `inspector`; `host` is recorded as the
    /// owner's host name.
    pub fn new(
        store: Arc<dyn RunRepository>,
        inspector: Arc<dyn WorkspaceInspector>,
        host: impl Into<String>,
    ) -> Self {
        Self {
            store,
            inspector,
            host: host.into(),
            redactor: Redactor::none(),
        }
    }

    /// Redact these secrets from everything persisted (#101 supplies the
    /// values; empty by default).
    #[must_use]
    pub fn with_redactor(mut self, redactor: Redactor) -> Self {
        self.redactor = redactor;
        self
    }

    /// Allocate and persist a queued run, as its owner.
    ///
    /// Stale non-terminal runs of the workspace (owner gone) are recovered
    /// first.
    ///
    /// # Errors
    ///
    /// [`RunStoreError::WorkspaceBusy`] (with the active run's ID) when
    /// another run of the workspace is active; workspace and state errors.
    pub async fn begin(
        &self,
        runner: Arc<dyn CommandRunner>,
        request: StartRun,
    ) -> Result<ActiveRun, LocalRunError> {
        let StartRun {
            plan,
            caller,
            definition,
            settings,
            parent_run_id,
        } = request;
        let source = self.inspector.identity(&settings.workspace_root).await?;
        let run_id = RunId::new_random();
        let settings = settings.with_run_id(run_id.to_string());
        let now = Utc::now();
        let (run, events) = Run::queue(NewRun {
            run_id,
            parent_run_id,
            plan: &plan,
            max_parallel: settings.max_parallel.get(),
            caller,
            source,
            definition,
            owner: OwnerRecord {
                pid: std::process::id(),
                host: self.host.clone(),
                started_at: now,
            },
            log_limits: settings.output_limits,
            shell: runner.shell().to_string(),
            created_at: now,
        });
        let records = number(run_id, 0, events);
        let run = redact_run(&self.redactor, &run)?;
        let records = redact_events(&self.redactor, &records);

        // A stale run blocks the workspace until it is recovered; recovering
        // one can reveal another (each was the only active run when its
        // owner died, so in practice there is at most one).
        let mut attempts = 0;
        let writer = loop {
            match self.store.create(&run, &records).await {
                Ok(writer) => break writer,
                Err(RunStoreError::StaleRun(stale)) if attempts < 8 => {
                    attempts += 1;
                    recover(self.store.as_ref(), &self.redactor, stale).await?;
                }
                Err(error) => return Err(error.into()),
            }
        };
        let writer: Arc<dyn RunWriter> =
            Arc::new(RedactingWriter::new(writer, self.redactor.clone()));
        let recorder = Arc::new(RunRecorder::new(
            run,
            plan.clone(),
            Arc::clone(&writer),
            Arc::clone(&self.store),
            Arc::clone(&self.inspector),
            settings.workspace_root.clone(),
        ));
        Ok(ActiveRun {
            run_id,
            plan,
            settings,
            runner,
            writer,
            recorder,
            redactor: self.redactor.clone(),
        })
    }
}

/// Number pending events from `after + 1`.
fn number(run_id: RunId, after: u64, events: Vec<PendingEvent>) -> Vec<RunEventRecord> {
    let at = Utc::now();
    events
        .into_iter()
        .zip(after + 1..)
        .map(|(event, seq)| RunEventRecord::new(run_id, seq, at, event))
        .collect()
}

/// A queued run owned by this process.
pub struct ActiveRun {
    run_id: RunId,
    plan: ExecutionPlan,
    settings: CoordinatorSettings,
    runner: Arc<dyn CommandRunner>,
    writer: Arc<dyn RunWriter>,
    recorder: Arc<RunRecorder>,
    redactor: Redactor,
}

impl std::fmt::Debug for ActiveRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveRun")
            .field("run_id", &self.run_id)
            .finish_non_exhaustive()
    }
}

impl ActiveRun {
    /// The allocated run ID (persisted already).
    pub fn run_id(&self) -> RunId {
        self.run_id
    }

    /// Execute the run to its end and release ownership.
    ///
    /// `cancel` cancels the run (SIGINT in the CLI); a cancel request
    /// recorded by another process cancels it too, within
    /// [`CANCEL_POLL_INTERVAL`]. Either is recorded once as
    /// `run.cancel_requested`.
    ///
    /// Outcomes:
    ///
    /// - a run that executed (whatever its status) returns `Ok` with the
    ///   persisted final document;
    /// - a run refused by the run-level checks is recorded `error` and
    ///   returns [`LocalRunError::Refused`];
    /// - when recording failed during the run, the coordinator ends it
    ///   `error`; the recorder then persists status `error` once more (over
    ///   any terminal status it could not persist, since `error` takes
    ///   precedence). If even that write fails, the lock is released and
    ///   [`LocalRunError::FinalStateLost`] is returned: the next reader
    ///   recovers the run as `interrupted`.
    ///
    /// # Errors
    ///
    /// See above.
    pub async fn execute(self, cancel: &CancellationToken) -> Result<Run, LocalRunError> {
        let sink = Arc::new(RedactingSink::new(
            Arc::clone(&self.recorder) as Arc<_>,
            self.redactor.clone(),
        ));
        // Stopped and awaited once the coordinator returns, so that a cancel
        // record it is writing completes before the final writes (aborting it
        // mid-write could leave an orphaned snapshot write that lands after
        // them). Aborted only when this future is dropped, so that a dropped
        // run never keeps the writer (and the owner lock) alive.
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let watcher = AbortOnDrop(Some(tokio::spawn(watch_cancel(
            Arc::clone(&self.recorder),
            Arc::clone(&self.writer),
            cancel.clone(),
            stopped,
        ))));
        let coordinator = LocalRunCoordinator::new(Arc::clone(&self.runner), self.settings);
        let result = coordinator
            .execute(
                &self.plan,
                cancel,
                sink,
                Arc::clone(&self.recorder) as Arc<_>,
            )
            .await;
        // The receiver is alive until the watcher returns; a send error only
        // means it already did.
        let _ = stop.send(());
        watcher.join().await;

        let outcome = match result {
            Err(rejection) => {
                let reason = format!("run refused before any job started: {rejection}");
                match self.recorder.fail_run(&reason).await {
                    Ok(()) => Err(LocalRunError::Refused {
                        run_id: self.run_id,
                        rejection,
                    }),
                    Err(error) => Err(LocalRunError::FinalStateLost {
                        run_id: self.run_id,
                        error,
                    }),
                }
            }
            Ok(report) => {
                let persisted = self.recorder.snapshot().await.status();
                let state_error = self.recorder.state_error();
                if report.status == RunStatus::Error
                    || state_error.is_some()
                    || !persisted.is_terminal()
                {
                    let reason = report
                        .error
                        .or(state_error)
                        .unwrap_or_else(|| "the run state could not be recorded".to_string());
                    self.recorder.fail_run(&reason).await.map_err(|error| {
                        LocalRunError::FinalStateLost {
                            run_id: self.run_id,
                            error,
                        }
                    })
                } else {
                    Ok(())
                }
            }
        };
        let released = self.writer.release().await;
        match (outcome, released) {
            // Returned documents are redacted like persisted ones.
            (Ok(()), Ok(())) => Ok(redact_run(&self.redactor, &self.recorder.snapshot().await)?),
            (Ok(()), Err(error)) => Err(LocalRunError::FinalStateLost {
                run_id: self.run_id,
                error,
            }),
            (Err(error), _) => Err(error),
        }
    }
}

/// Aborts a task when dropped before it was joined.
struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortOnDrop {
    /// Wait for the task to end.
    async fn join(mut self) {
        if let Some(handle) = self.0.take() {
            if let Err(error) = handle.await {
                tracing::error!(%error, "the cancel watcher failed");
            }
        }
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// Watch for a cancel: the caller's token, or a request recorded in the
/// run's state by another process. Records `run.cancel_requested` once.
/// Returns without recording when `stop` fires first (the run has ended).
async fn watch_cancel(
    recorder: Arc<RunRecorder>,
    writer: Arc<dyn RunWriter>,
    cancel: CancellationToken,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) {
    loop {
        tokio::select! {
            biased;
            _ = &mut stop => return,
            () = cancel.cancelled() => break,
            () = tokio::time::sleep(CANCEL_POLL_INTERVAL) => {
                match writer.cancel_requested().await {
                    Ok(true) => {
                        cancel.cancel();
                        break;
                    }
                    Ok(false) => {}
                    Err(error) => tracing::warn!(%error, "cannot check for a cancel request"),
                }
            }
        }
    }
    if let Err(error) = recorder.record_cancel_requested().await {
        tracing::error!(%error, "cannot record the cancel request");
    }
}

/// Recover a run whose owner is gone: take its lock, mark it interrupted,
/// append the events, release. Returns the run as stored afterwards. A run
/// whose owner is alive, or that is already terminal, is left alone.
///
/// # Errors
///
/// State errors.
pub async fn recover(
    store: &dyn RunRepository,
    redactor: &Redactor,
    id: RunId,
) -> Result<Run, RunStoreError> {
    let Some(writer) = store.take_over(id).await? else {
        return Ok(store.load(id).await?.run);
    };
    let result = async {
        let mut run = store.load(id).await?.run;
        if run.status().is_terminal() {
            return Ok(run);
        }
        let events = run
            .interrupt(Utc::now())
            .map_err(|e| RunStoreError::Corrupt(e.to_string()))?;
        attach_excerpts(store, &mut run).await;
        let records = number(id, writer.last_seq(), events);
        writer
            .append_events(&redact_events(redactor, &records))
            .await?;
        writer.save(&redact_run(redactor, &run)?).await?;
        Ok(run)
    }
    .await;
    let released = writer.release().await;
    let run = result?;
    released?;
    Ok(run)
}

/// The outcome of a cancel request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelOutcome {
    /// The run.
    pub run_id: RunId,
    /// Its status when the request was handled. A terminal status means
    /// nothing was requested (cancel is idempotent and not an error).
    pub status: RunState,
    /// Whether a request was recorded for the owner to observe.
    pub requested: bool,
}

/// Read-side use cases over the run state of one workspace; usable from
/// any process while or after a run executes.
#[derive(Clone)]
pub struct RunQueries {
    store: Arc<dyn RunRepository>,
    redactor: Redactor,
}

impl std::fmt::Debug for RunQueries {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunQueries").finish_non_exhaustive()
    }
}

impl RunQueries {
    /// Queries over `store`.
    pub fn new(store: Arc<dyn RunRepository>) -> Self {
        Self {
            store,
            redactor: Redactor::none(),
        }
    }

    /// Redact these secrets from what recovery writes.
    #[must_use]
    pub fn with_redactor(mut self, redactor: Redactor) -> Self {
        self.redactor = redactor;
        self
    }

    /// Resolve `reference` and recover the run if its owner is gone.
    async fn current(&self, reference: &str) -> Result<Run, LocalRunError> {
        let id = self.store.resolve(reference).await?;
        let stored = self.store.load(id).await?;
        if stored.run.status().is_terminal() || stored.owner_alive {
            return Ok(stored.run);
        }
        Ok(recover(self.store.as_ref(), &self.redactor, id).await?)
    }

    /// The result document of a run (`latest`, a full ID or a unique
    /// prefix of at least 8 characters).
    ///
    /// # Errors
    ///
    /// `run_not_found`, `ambiguous_run_id`, `invalid_argument`, `state_io`.
    pub async fn get(&self, reference: &str) -> Result<Run, LocalRunError> {
        self.current(reference).await
    }

    /// Every run of the workspace, most recently created first; stale runs
    /// are recovered on the way.
    ///
    /// # Errors
    ///
    /// `state_io`.
    pub async fn list(&self) -> Result<Vec<Run>, LocalRunError> {
        let mut runs = Vec::new();
        for stored in self.store.list().await? {
            if stored.run.status().is_terminal() || stored.owner_alive {
                runs.push(stored.run);
            } else {
                runs.push(recover(self.store.as_ref(), &self.redactor, stored.run.run_id()).await?);
            }
        }
        Ok(runs)
    }

    /// Events after the cursor `after`, at most `limit` (default and
    /// maximum 1000), with the cursor to resume from.
    ///
    /// # Errors
    ///
    /// As [`RunQueries::get`].
    pub async fn events(
        &self,
        reference: &str,
        after: u64,
        limit: Option<usize>,
    ) -> Result<EventPage, LocalRunError> {
        let run = self.current(reference).await?;
        let limit = limit.unwrap_or(MAX_EVENT_PAGE);
        if limit == 0 || limit > MAX_EVENT_PAGE {
            return Err(RunStoreError::InvalidArgument(format!(
                "event limit {limit} must be between 1 and {MAX_EVENT_PAGE}"
            ))
            .into());
        }
        Ok(self.store.read_events(run.run_id(), after, limit).await?)
    }

    /// A bounded slice of one step's stdout or stderr.
    ///
    /// # Errors
    ///
    /// As [`RunQueries::get`], plus `invalid_argument` for limits above the
    /// maximums.
    pub async fn log(
        &self,
        reference: &str,
        request: &LogSliceRequest,
    ) -> Result<LogSlice, LocalRunError> {
        request.validate()?;
        let run = self.current(reference).await?;
        Ok(self.store.read_log(run.run_id(), request).await?)
    }

    /// Request the cancellation of a run. Idempotent: a terminal run reports
    /// its status; a run whose owner is gone is recovered (`interrupted`);
    /// otherwise the request is recorded and the owner observes it within a
    /// second.
    ///
    /// # Errors
    ///
    /// As [`RunQueries::get`].
    pub async fn cancel(&self, reference: &str) -> Result<CancelOutcome, LocalRunError> {
        let run = self.current(reference).await?;
        if run.status().is_terminal() {
            return Ok(CancelOutcome {
                run_id: run.run_id(),
                status: run.status(),
                requested: false,
            });
        }
        self.store.request_cancel(run.run_id()).await?;
        Ok(CancelOutcome {
            run_id: run.run_id(),
            status: run.status(),
            requested: true,
        })
    }
}

// Backed by the real file store and inspector; Windows is deferred (D11).
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::domain::execution::store::{LogKey, LogRange, LogSliceRequest, StoredRun};
    use crate::domain::execution::{
        OutputChunk, OutputSink, OutputStream, PlanOptions, RunEventType, StepOutcome, StepRequest,
        StepStart, StepStatus, DEFAULT_SHELL,
    };
    use crate::domain::value_objects::pipeline_config::{Job, PipelineConfig, Stage, Trigger};
    use crate::infrastructure::git::FsWorkspaceInspector;
    use crate::infrastructure::storage::FileRunStore;
    use async_trait::async_trait;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    /// Interprets commands without spawning: `ok`, `fail`, and
    /// `say:<a>|<b>` (writes `a` then `b` to stdout as two chunks).
    struct ScriptedRunner;

    #[async_trait]
    impl CommandRunner for ScriptedRunner {
        fn shell(&self) -> &str {
            DEFAULT_SHELL
        }
        fn check_platform(&self) -> Result<(), PreflightRejection> {
            Ok(())
        }
        async fn resolve_working_directory(
            &self,
            root: &Path,
            relative: Option<&str>,
        ) -> Result<PathBuf, PreflightRejection> {
            Ok(root.join(relative.unwrap_or("")))
        }
        async fn run_step(
            &self,
            request: &StepRequest,
            _cancel: &CancellationToken,
            output: &dyn OutputSink,
        ) -> StepOutcome {
            let _ = output
                .step_started(StepStart {
                    job: request.job(),
                    attempt: request.attempt(),
                    step: request.index(),
                    process_group: Some(4242),
                })
                .await;
            let command = request.command();
            let status = if let Some(parts) = command.strip_prefix("say:") {
                for part in parts.split('|') {
                    output
                        .write(OutputChunk {
                            job: request.job(),
                            attempt: request.attempt(),
                            step: request.index(),
                            stream: OutputStream::Stdout,
                            data: part.as_bytes(),
                        })
                        .await
                        .unwrap();
                }
                StepStatus::Succeeded
            } else if command == "fail" {
                StepStatus::Failed
            } else {
                StepStatus::Succeeded
            };
            let mut outcome = StepOutcome::not_started(request.index(), command, status);
            outcome.exit_code = Some(i32::from(status == StepStatus::Failed));
            outcome
        }
    }

    /// Wraps a [`FileRunStore`]; its writers fail to save a terminal
    /// snapshot `failures` times, and a running one `running_failures`
    /// times.
    struct FaultyStore {
        inner: FileRunStore,
        failures: Arc<Mutex<usize>>,
        running_failures: Arc<Mutex<usize>>,
    }

    struct FaultyWriter {
        inner: Box<dyn RunWriter>,
        failures: Arc<Mutex<usize>>,
        running_failures: Arc<Mutex<usize>>,
    }

    /// Consume one injected failure, if any are left.
    fn take_failure(failures: &Mutex<usize>) -> bool {
        let mut left = failures.lock().unwrap();
        if *left == 0 {
            return false;
        }
        *left -= 1;
        true
    }

    #[async_trait]
    impl RunWriter for FaultyWriter {
        fn run_id(&self) -> RunId {
            self.inner.run_id()
        }
        fn last_seq(&self) -> u64 {
            self.inner.last_seq()
        }
        async fn append_events(&self, events: &[RunEventRecord]) -> Result<(), RunStoreError> {
            self.inner.append_events(events).await
        }
        async fn save(&self, run: &Run) -> Result<(), RunStoreError> {
            if run.status().is_terminal() && take_failure(&self.failures) {
                return Err(RunStoreError::io("write run.json", "injected disk failure"));
            }
            if run.status() == RunState::Running && take_failure(&self.running_failures) {
                return Err(RunStoreError::io(
                    "write run.json",
                    "injected mid-run failure",
                ));
            }
            self.inner.save(run).await
        }
        async fn write_log(&self, key: LogKey, data: &[u8]) -> Result<(), RunStoreError> {
            self.inner.write_log(key, data).await
        }
        async fn cancel_requested(&self) -> Result<bool, RunStoreError> {
            self.inner.cancel_requested().await
        }
        async fn release(&self) -> Result<(), RunStoreError> {
            self.inner.release().await
        }
    }

    #[async_trait]
    impl RunRepository for FaultyStore {
        async fn create(
            &self,
            run: &Run,
            events: &[RunEventRecord],
        ) -> Result<Box<dyn RunWriter>, RunStoreError> {
            Ok(Box::new(FaultyWriter {
                inner: self.inner.create(run, events).await?,
                failures: Arc::clone(&self.failures),
                running_failures: Arc::clone(&self.running_failures),
            }))
        }
        async fn load(&self, id: RunId) -> Result<StoredRun, RunStoreError> {
            self.inner.load(id).await
        }
        async fn list(&self) -> Result<Vec<StoredRun>, RunStoreError> {
            self.inner.list().await
        }
        async fn resolve(&self, reference: &str) -> Result<RunId, RunStoreError> {
            self.inner.resolve(reference).await
        }
        async fn take_over(&self, id: RunId) -> Result<Option<Box<dyn RunWriter>>, RunStoreError> {
            self.inner.take_over(id).await
        }
        async fn read_events(
            &self,
            id: RunId,
            after: u64,
            limit: usize,
        ) -> Result<EventPage, RunStoreError> {
            self.inner.read_events(id, after, limit).await
        }
        async fn read_log(
            &self,
            id: RunId,
            request: &LogSliceRequest,
        ) -> Result<LogSlice, RunStoreError> {
            self.inner.read_log(id, request).await
        }
        async fn request_cancel(&self, id: RunId) -> Result<(), RunStoreError> {
            self.inner.request_cancel(id).await
        }
    }

    fn plan(commands: &[&str]) -> (PipelineConfig, ExecutionPlan) {
        let mut job = Job::new("job".into());
        job.commands = commands.iter().map(|c| (*c).to_string()).collect();
        let config = PipelineConfig::new(
            vec![Stage::new("only".into(), vec![job])],
            vec![Trigger::Manual],
        );
        let plan = ExecutionPlan::build(&config, &PlanOptions::default()).unwrap();
        (config, plan)
    }

    fn start(root: &Path, commands: &[&str]) -> StartRun {
        let (config, plan) = plan(commands);
        StartRun {
            plan,
            caller: Caller::Cli,
            definition: DefinitionIdentity::new("pipeline.yaml", b"bytes", &config),
            settings: CoordinatorSettings::new(root),
            parent_run_id: None,
        }
    }

    fn service(store: Arc<dyn RunRepository>) -> RunStateService {
        RunStateService::new(store, Arc::new(FsWorkspaceInspector::new()), "test-host")
    }

    async fn run_with_failures(root: &Path, failures: usize) -> Result<Run, LocalRunError> {
        run_with_faults(root, failures, 0).await
    }

    async fn run_with_faults(
        root: &Path,
        failures: usize,
        running_failures: usize,
    ) -> Result<Run, LocalRunError> {
        let store = Arc::new(FaultyStore {
            inner: FileRunStore::new(root),
            failures: Arc::new(Mutex::new(failures)),
            running_failures: Arc::new(Mutex::new(running_failures)),
        });
        let active = service(store)
            .begin(Arc::new(ScriptedRunner), start(root, &["ok"]))
            .await
            .unwrap();
        active.execute(&CancellationToken::new()).await
    }

    #[tokio::test]
    async fn a_failed_final_write_ends_the_run_error_when_a_retry_persists_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let run = run_with_failures(&root, 1).await.unwrap();
        assert_eq!(run.status(), RunState::Error);
        assert!(run.error().unwrap().contains("injected disk failure"));

        let queries = RunQueries::new(Arc::new(FileRunStore::new(&root)));
        let stored = queries.get("latest").await.unwrap();
        assert_eq!(stored.status(), RunState::Error);
        assert_eq!(
            stored.job("job").unwrap().status,
            crate::domain::execution::JobStatus::Succeeded
        );
        let events = queries.events("latest", 0, None).await.unwrap().events;
        let last = events.last().unwrap();
        assert_eq!(last.kind, RunEventType::RunFinished);
        assert_eq!(last.data["status"], "error", "the last run.finished wins");
    }

    #[tokio::test]
    async fn a_mid_run_write_failure_ends_the_run_error_with_its_reason() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let run = run_with_faults(&root, 0, 1).await.unwrap();
        assert_eq!(run.status(), RunState::Error);
        assert!(
            run.error()
                .is_some_and(|e| e.contains("injected mid-run failure")),
            "{:?}",
            run.error()
        );
        let stored = RunQueries::new(Arc::new(FileRunStore::new(&root)))
            .get("latest")
            .await
            .unwrap();
        assert_eq!(stored, run, "the reason is persisted");
    }

    #[tokio::test]
    async fn a_lost_final_state_is_returned_and_recovered_as_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let error = run_with_failures(&root, usize::MAX).await.unwrap_err();
        assert!(
            matches!(error, LocalRunError::FinalStateLost { .. }),
            "{error}"
        );
        assert_eq!(error.code(), "state_io");

        let queries = RunQueries::new(Arc::new(FileRunStore::new(&root)));
        let run = queries.get("latest").await.unwrap();
        assert_eq!(run.status(), RunState::Interrupted, "the lock was released");
        let events = queries.events("latest", 0, None).await.unwrap().events;
        assert_eq!(events.last().unwrap().kind, RunEventType::RunInterrupted);
    }

    #[tokio::test]
    async fn secrets_split_across_chunks_never_reach_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let store = Arc::new(FileRunStore::new(&root));
        let service = service(store.clone()).with_redactor(Redactor::new(["tok3n-value"]).unwrap());
        let active = service
            .begin(
                Arc::new(ScriptedRunner),
                start(&root, &["say:a tok3n|-value b|", "echo tok3n-value"]),
            )
            .await
            .unwrap();
        let run = active.execute(&CancellationToken::new()).await.unwrap();
        assert_eq!(run.status(), RunState::Succeeded);
        assert_eq!(
            run.job("job").unwrap().attempts[0].steps[1].command,
            "echo ***"
        );

        let slice = RunQueries::new(store)
            .log(
                "latest",
                &LogSliceRequest {
                    job: "job".into(),
                    attempt: 1,
                    step: 0,
                    stream: OutputStream::Stdout,
                    range: LogRange::Bytes {
                        offset: 0,
                        limit: 1024,
                    },
                },
            )
            .await
            .unwrap();
        assert_eq!(slice.data, b"a *** b");
        assert!(slice.eof);
        assert_eq!(
            run.job("job").unwrap().attempts[0].steps[0]
                .logs
                .stdout
                .bytes,
            7,
            "sizes count the redacted stream"
        );
        for entry in walk(&root.join(".ferrous/state")) {
            let bytes = std::fs::read(&entry).unwrap();
            assert!(
                !bytes.windows(11).any(|w| w == b"tok3n-value"),
                "secret persisted in {}",
                entry.display()
            );
        }
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files.extend(walk(&path));
            } else {
                files.push(path);
            }
        }
        files
    }
}
