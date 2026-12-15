//! The store-backed run recorder (#100) and the redaction wrappers it writes
//! through.
//!
//! [`RunRecorder`] implements the coordinator's
//! [`ExecutionObserver`] and the runner's [`OutputSink`]: every transition
//! the scheduler or runner reports is applied to the [`Run`] aggregate, which
//! returns the events it causes; the recorder numbers them, appends them and
//! saves the snapshot through the run's [`RunWriter`]. Output chunks go to the
//! writer's bounded step logs.
//!
//! Redaction happens here, in the application, before any storage adapter
//! sees a byte (spec 08, "Secrets and redaction"): [`RedactingSink`] redacts
//! output streams (with carry-over across chunks) and [`RedactingWriter`]
//! redacts the free-text fields of events and snapshots.

use crate::domain::execution::run::{LogExcerpt, PendingEvent};
use crate::domain::execution::store::{LogKey, LogRange, LogSliceRequest, RunStoreError};
use crate::domain::execution::{
    required_jobs_verdict, ExecutionEvent, ExecutionObserver, ExecutionPlan, JobOutcome,
    ObserverError, OutputChunk, OutputSink, OutputSinkError, OutputStream, Redactor, Run,
    RunEventRecord, RunId, RunRepository, RunState, RunStatus, RunWriter, StepEnd, StepLogs,
    StepStart, StreamRedactor, TransitionError, WorkspaceInspector,
};
use crate::domain::execution::{LogSummary, OutputLimits};
use async_trait::async_trait;
use chrono::Utc;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

/// Lines of a failure excerpt.
pub const EXCERPT_LINES: usize = 50;
/// Bytes of a failure excerpt.
pub const EXCERPT_BYTES: usize = 8 * 1024;

/// JSON keys whose string values are free text that could carry a secret.
/// Enum values (statuses, reasons) are never touched, so a secret that
/// happens to equal a status name cannot corrupt a document.
const FREE_TEXT_KEYS: [&str; 6] = [
    "command",
    "commands",
    "error",
    "output_error",
    "message",
    "lines",
];

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Redact the free-text fields of a JSON document in place.
pub fn redact_document(redactor: &Redactor, value: &mut Value) {
    if redactor.is_empty() {
        return;
    }
    match value {
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                if FREE_TEXT_KEYS.contains(&key.as_str()) {
                    redactor.redact_value(item);
                } else {
                    redact_document(redactor, item);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| redact_document(redactor, v)),
        _ => {}
    }
}

/// Redact a run snapshot.
///
/// # Errors
///
/// The redacted document no longer parses (cannot happen: only free-text
/// strings change).
pub fn redact_run(redactor: &Redactor, run: &Run) -> Result<Run, RunStoreError> {
    if redactor.is_empty() {
        return Ok(run.clone());
    }
    let mut value =
        serde_json::to_value(run).map_err(|e| RunStoreError::io("serialize run snapshot", e))?;
    redact_document(redactor, &mut value);
    serde_json::from_value(value).map_err(|e| RunStoreError::io("redact run snapshot", e))
}

/// Redact events.
pub fn redact_events(redactor: &Redactor, events: &[RunEventRecord]) -> Vec<RunEventRecord> {
    events
        .iter()
        .cloned()
        .map(|mut event| {
            redact_document(redactor, &mut event.data);
            event
        })
        .collect()
}

/// A [`RunWriter`] that redacts events and snapshots before the wrapped
/// writer persists them. Log output must already be redacted (by
/// [`RedactingSink`], which sees chunk boundaries).
pub struct RedactingWriter {
    inner: Box<dyn RunWriter>,
    redactor: Redactor,
}

impl RedactingWriter {
    /// Wrap `inner`.
    pub fn new(inner: Box<dyn RunWriter>, redactor: Redactor) -> Self {
        Self { inner, redactor }
    }
}

#[async_trait]
impl RunWriter for RedactingWriter {
    fn run_id(&self) -> RunId {
        self.inner.run_id()
    }

    fn last_seq(&self) -> u64 {
        self.inner.last_seq()
    }

    async fn append_events(&self, events: &[RunEventRecord]) -> Result<(), RunStoreError> {
        self.inner
            .append_events(&redact_events(&self.redactor, events))
            .await
    }

    async fn save(&self, run: &Run) -> Result<(), RunStoreError> {
        self.inner.save(&redact_run(&self.redactor, run)?).await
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

type StreamKey = (String, u32, usize, OutputStream);

/// An [`OutputSink`] that redacts every stream before forwarding it.
///
/// A secret split across chunks is still replaced: each stream keeps its
/// possible secret prefix back until the next chunk, and the step's end
/// flushes it.
pub struct RedactingSink {
    inner: Arc<dyn OutputSink>,
    redactor: Redactor,
    streams: Mutex<HashMap<StreamKey, StreamRedactor>>,
}

impl RedactingSink {
    /// Wrap `inner`.
    pub fn new(inner: Arc<dyn OutputSink>, redactor: Redactor) -> Self {
        Self {
            inner,
            redactor,
            streams: Mutex::new(HashMap::new()),
        }
    }
}

#[async_trait]
impl OutputSink for RedactingSink {
    async fn write(&self, chunk: OutputChunk<'_>) -> Result<(), OutputSinkError> {
        if self.redactor.is_empty() {
            return self.inner.write(chunk).await;
        }
        let data = {
            let mut streams = lock(&self.streams);
            streams
                .entry((
                    chunk.job.to_string(),
                    chunk.attempt,
                    chunk.step,
                    chunk.stream,
                ))
                .or_insert_with(|| self.redactor.stream())
                .push(chunk.data)
        };
        if data.is_empty() {
            return Ok(());
        }
        self.inner
            .write(OutputChunk {
                data: &data,
                ..chunk
            })
            .await
    }

    async fn step_started(&self, start: StepStart<'_>) -> Result<(), OutputSinkError> {
        self.inner.step_started(start).await
    }

    async fn step_finished(&self, end: StepEnd<'_>) -> Result<(), OutputSinkError> {
        for stream in [OutputStream::Stdout, OutputStream::Stderr] {
            let rest = lock(&self.streams)
                .remove(&(end.job.to_string(), end.attempt, end.outcome.index, stream))
                .map_or_else(Vec::new, |mut s| s.finish());
            if !rest.is_empty() {
                self.inner
                    .write(OutputChunk {
                        job: end.job,
                        attempt: end.attempt,
                        step: end.outcome.index,
                        stream,
                        data: &rest,
                    })
                    .await?;
            }
        }
        self.inner.step_finished(end).await
    }
}

/// Mutable state of a recorder, behind one async lock so that events are
/// numbered and written in order.
struct RecorderState {
    run: Run,
    outcomes: Vec<JobOutcome>,
}

/// Records one run: the observer and output sink of its coordinator.
pub struct RunRecorder {
    state: tokio::sync::Mutex<RecorderState>,
    writer: Arc<dyn RunWriter>,
    store: Arc<dyn RunRepository>,
    inspector: Arc<dyn WorkspaceInspector>,
    workspace_root: PathBuf,
    plan: ExecutionPlan,
    log_bytes: Mutex<HashMap<LogKey, u64>>,
    /// The run's log limits (fixed for its life).
    limits: OutputLimits,
    /// The first state error; every later observer call fails with it, so
    /// the coordinator ends the run `error`.
    state_error: Mutex<Option<String>>,
}

impl RunRecorder {
    /// A recorder for `run`, already persisted (queued) through `writer`.
    pub fn new(
        run: Run,
        plan: ExecutionPlan,
        writer: Arc<dyn RunWriter>,
        store: Arc<dyn RunRepository>,
        inspector: Arc<dyn WorkspaceInspector>,
        workspace_root: PathBuf,
    ) -> Self {
        Self {
            limits: run.log_limits(),
            state: tokio::sync::Mutex::new(RecorderState {
                run,
                outcomes: Vec::new(),
            }),
            writer,
            store,
            inspector,
            workspace_root,
            plan,
            log_bytes: Mutex::new(HashMap::new()),
            state_error: Mutex::new(None),
        }
    }

    /// The run as recorded so far.
    pub async fn snapshot(&self) -> Run {
        self.state.lock().await.run.clone()
    }

    /// The first state error, if any.
    pub fn state_error(&self) -> Option<String> {
        lock(&self.state_error).clone()
    }

    fn note_error(&self, error: &str) {
        lock(&self.state_error).get_or_insert_with(|| error.to_string());
    }

    /// Number, append and save: events first (each batch is all or
    /// nothing), then the snapshot.
    async fn commit(&self, run: &Run, events: Vec<PendingEvent>) -> Result<(), RunStoreError> {
        if !events.is_empty() {
            let at = Utc::now();
            let first = self.writer.last_seq() + 1;
            let records: Vec<_> = events
                .into_iter()
                .zip(first..)
                .map(|(event, seq)| RunEventRecord::new(run.run_id(), seq, at, event))
                .collect();
            self.writer.append_events(&records).await?;
        }
        self.writer.save(run).await
    }

    /// Apply a transition and persist it. A store error is remembered and
    /// returned.
    async fn apply<F>(&self, transition: F) -> Result<(), String>
    where
        F: FnOnce(&mut RecorderState) -> Result<Vec<PendingEvent>, TransitionError>,
    {
        let mut state = self.state.lock().await;
        let events = transition(&mut state).map_err(|e| {
            let message = e.to_string();
            self.note_error(&message);
            message
        })?;
        self.commit(&state.run, events).await.map_err(|e| {
            let message = e.to_string();
            self.note_error(&message);
            message
        })
    }

    /// Record a cancel request (once; nothing on a terminal run).
    ///
    /// # Errors
    ///
    /// The state could not be written.
    pub async fn record_cancel_requested(&self) -> Result<(), String> {
        self.apply(|state| Ok(state.run.request_cancel())).await
    }

    /// End the run `error` with `reason` (allowed over an unpersisted
    /// terminal status) and persist it.
    ///
    /// # Errors
    ///
    /// The state could not be written.
    pub async fn fail_run(&self, reason: &str) -> Result<(), RunStoreError> {
        let mut state = self.state.lock().await;
        let events = state.run.fail(reason, Utc::now());
        if events.is_empty() && state.run.status() == RunState::Error {
            // Already `error`; persist again in case the last save failed.
            return self.writer.save(&state.run).await;
        }
        self.commit(&state.run, events).await
    }

    fn log_key(
        &self,
        job: &str,
        attempt: u32,
        step: usize,
        stream: OutputStream,
    ) -> Option<LogKey> {
        self.plan.job_by_name(job).map(|j| LogKey {
            job: j.key(),
            attempt,
            step,
            stream,
        })
    }

    fn summary(&self, job: &str, attempt: u32, step: usize, stream: OutputStream) -> LogSummary {
        let bytes = self
            .log_key(job, attempt, step, stream)
            .and_then(|key| lock(&self.log_bytes).get(&key).copied())
            .unwrap_or(0);
        LogSummary::from_total(bytes, self.limits)
    }

    async fn finish_run(&self, status: RunStatus) -> Result<(), String> {
        let digest = match self.inspector.digest(&self.workspace_root).await {
            Ok(digest) => Some(digest),
            Err(error) => {
                tracing::warn!(%error, "cannot compute the source digest at finish; the run counts as changed");
                None
            }
        };
        let mut state = self.state.lock().await;
        let mut outcomes = state.outcomes.clone();
        outcomes.sort_by_key(|o| o.key);
        let verdict = required_jobs_verdict(&self.plan, &outcomes, status);
        let events = state
            .run
            .finish(status, &verdict, digest, Utc::now())
            .map_err(|e| {
                let message = e.to_string();
                self.note_error(&message);
                message
            })?;
        self.attach_excerpts(&mut state.run).await;
        self.commit(&state.run, events).await.map_err(|e| {
            let message = e.to_string();
            self.note_error(&message);
            message
        })
    }

    /// Fill each failure's excerpt: the last lines of its step's stderr
    /// (stdout when stderr is empty), at most [`EXCERPT_LINES`] lines and
    /// [`EXCERPT_BYTES`] bytes. A log that cannot be read leaves the excerpt
    /// empty; the failure itself is still reported.
    async fn attach_excerpts(&self, run: &mut Run) {
        let failures = run.failures().to_vec();
        for (index, failure) in failures.iter().enumerate() {
            for stream in [OutputStream::Stderr, OutputStream::Stdout] {
                let request = LogSliceRequest {
                    job: failure.job.clone(),
                    attempt: failure.attempt,
                    step: failure.step,
                    stream,
                    range: LogRange::Tail {
                        lines: EXCERPT_LINES,
                    },
                };
                match self.store.read_log(run.run_id(), &request).await {
                    Ok(slice) if !slice.data.is_empty() => {
                        run.set_failure_excerpt(
                            index,
                            excerpt(stream, &slice.data, slice.first_line.unwrap_or(1)),
                        );
                        break;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(%error, job = %failure.job, "cannot read the failure excerpt");
                        break;
                    }
                }
            }
        }
    }
}

/// Bound an excerpt to [`EXCERPT_BYTES`], cutting at a line start.
fn excerpt(stream: OutputStream, data: &[u8], first_line: u64) -> LogExcerpt {
    let mut start = data.len().saturating_sub(EXCERPT_BYTES);
    let mut from_line = first_line;
    if start > 0 {
        from_line += data[..start]
            .iter()
            .fold(0, |n, b| n + u64::from(*b == b'\n'));
        if let Some(newline) = data[start..].iter().position(|b| *b == b'\n') {
            if start + newline + 1 < data.len() {
                start += newline + 1;
                from_line += 1;
            }
        }
    }
    let text = String::from_utf8_lossy(&data[start..]);
    let lines = text
        .strip_suffix('\n')
        .unwrap_or(&text)
        .split('\n')
        .map(str::to_string)
        .collect();
    LogExcerpt {
        stream,
        from_line,
        lines,
    }
}

#[async_trait]
impl ExecutionObserver for RunRecorder {
    async fn on_event(&self, event: &ExecutionEvent) -> Result<(), ObserverError> {
        let now = Utc::now();
        let result = match event {
            ExecutionEvent::RunStarted { .. } => self.apply(|s| s.run.start(now)).await,
            ExecutionEvent::JobStarted { key, .. } => {
                self.apply(|s| s.run.start_job(*key, now)).await
            }
            ExecutionEvent::AttemptStarted { key, attempt, .. } => {
                self.apply(|s| s.run.start_attempt(*key, *attempt, now))
                    .await
            }
            ExecutionEvent::AttemptFinished { key, outcome } => {
                self.apply(|s| s.run.finish_attempt(*key, outcome, now))
                    .await
            }
            ExecutionEvent::JobFinished { outcome } => {
                self.apply(|s| {
                    let events = s.run.finish_job(outcome, now)?;
                    s.outcomes.push((**outcome).clone());
                    Ok(events)
                })
                .await
            }
            ExecutionEvent::RunFinished { status } => self.finish_run(*status).await,
        };
        match (result, self.state_error()) {
            (Err(error), _) | (Ok(()), Some(error)) => Err(ObserverError(error)),
            (Ok(()), None) => Ok(()),
        }
    }
}

#[async_trait]
impl OutputSink for RunRecorder {
    async fn write(&self, chunk: OutputChunk<'_>) -> Result<(), OutputSinkError> {
        let Some(key) = self.log_key(chunk.job, chunk.attempt, chunk.step, chunk.stream) else {
            return Err(OutputSinkError(format!("unknown job '{}'", chunk.job)));
        };
        match self.writer.write_log(key, chunk.data).await {
            Ok(()) => {
                *lock(&self.log_bytes).entry(key).or_default() += chunk.data.len() as u64;
                Ok(())
            }
            Err(error) => {
                let message = error.to_string();
                self.note_error(&message);
                Err(OutputSinkError(message))
            }
        }
    }

    async fn step_started(&self, start: StepStart<'_>) -> Result<(), OutputSinkError> {
        let now = Utc::now();
        self.apply(|s| {
            s.run.start_step(
                start.job,
                start.attempt,
                start.step,
                start.process_group,
                now,
            )
        })
        .await
        .map_err(OutputSinkError)
    }

    async fn step_finished(&self, end: StepEnd<'_>) -> Result<(), OutputSinkError> {
        let index = end.outcome.index;
        let logs = StepLogs {
            stdout: self.summary(end.job, end.attempt, index, OutputStream::Stdout),
            stderr: self.summary(end.job, end.attempt, index, OutputStream::Stderr),
        };
        self.apply(|s| s.run.finish_step(end.job, end.attempt, end.outcome, logs))
            .await
            .map_err(OutputSinkError)
    }
}
