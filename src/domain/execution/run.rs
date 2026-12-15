//! The local `Run` aggregate (spec 08, "Lifecycle", "Result document",
//! "Event stream"; #100).
//!
//! A [`Run`] holds the Run > Job > Attempt > Step state of one local run and
//! is, serialized, the `ferrous.run-result/v1` document. It changes only
//! through the transition methods below, each fed by an actual scheduler or
//! runner outcome (an [`ExecutionEvent`](super::observer::ExecutionEvent), a
//! [`StepOutcome`], a [`JobOutcome`]) or by recovery. Transitions only move
//! forward and every one returns the [`PendingEvent`]s it causes; nothing
//! sets a status by assertion.
//!
//! The local `Run` is separate from the server `Build` aggregate. Mapping for
//! the day a server executes the same plan: run → `Build` (run ID → build
//! ID, `source.head` → commit, jobs → `Job` entities), `run.started` →
//! `BuildStarted`, `run.finished` → `BuildCompleted` / `BuildFailed` /
//! `BuildCancelled` by status, `job.*` → the job events of spec 05.

use super::attempt::AttemptOutcome;
use super::diagnostic::Diagnostic;
use super::identity::{DefinitionIdentity, EngineInfo, SourceIdentity};
use super::output::OutputStream;
use super::plan::{ExecutionPlan, JobKey, RunMode};
use super::scheduling::{JobOutcome, JobStatus, RequiredJobsVerdict, RunStatus, SkipReason};
use super::step::{LogSummary, OutputLimits, StepOutcome, StepStatus};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fmt;
use std::time::{Duration, SystemTime};
use uuid::Uuid;

/// `schema` of the result document.
pub const RUN_RESULT_SCHEMA: &str = "ferrous.run-result/v1";
/// `schema` of an event.
pub const RUN_EVENT_SCHEMA: &str = "ferrous.run-event/v1";

/// A run ID: a random UUID (v4), rendered lower-case and hyphenated (D9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RunId(Uuid);

impl RunId {
    /// A new random run ID.
    pub fn new_random() -> Self {
        Self(Uuid::new_v4())
    }

    /// Parse a full run ID (any UUID spelling; rendered canonically).
    pub fn parse(value: &str) -> Option<Self> {
        Uuid::parse_str(value).ok().map(Self)
    }

    /// The UUID.
    pub fn as_uuid(&self) -> &Uuid {
        &self.0
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.hyphenated())
    }
}

/// Run status, including the non-terminal and recovery states the scheduler
/// does not produce (spec 08, "States").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    /// Run ID allocated and persisted; the coordinator has not started.
    Queued,
    /// The coordinator passed its run-level checks; not every job is
    /// terminal.
    Running,
    /// Terminal: no job failed, timed out, was cancelled or errored.
    Succeeded,
    /// Terminal: at least one job failed, timed out or errored.
    Failed,
    /// Terminal: cancellation took effect.
    Cancelled,
    /// Terminal: the owning process disappeared.
    Interrupted,
    /// Terminal: Ferrous itself could not continue.
    Error,
}

impl RunState {
    /// Whether the state is final.
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Queued | Self::Running)
    }

    /// The stable `snake_case` name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
            Self::Error => "error",
        }
    }
}

impl From<RunStatus> for RunState {
    fn from(status: RunStatus) -> Self {
        match status {
            RunStatus::Succeeded => Self::Succeeded,
            RunStatus::Failed => Self::Failed,
            RunStatus::Cancelled => Self::Cancelled,
            RunStatus::Error => Self::Error,
        }
    }
}

impl fmt::Display for RunState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Which client started a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Caller {
    /// The `run` CLI.
    Cli,
    /// The TUI.
    Tui,
    /// The stdio MCP server.
    Mcp,
}

/// Step status in the run, including the states the runner does not report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepRunStatus {
    /// Not started yet.
    Pending,
    /// The process is running.
    Running,
    /// Exit code 0.
    Succeeded,
    /// Non-zero exit code or a signal.
    Failed,
    /// The process could not be started.
    SpawnFailed,
    /// Killed because the job timeout expired.
    TimedOut,
    /// Killed because the run was cancelled.
    Cancelled,
    /// An earlier step did not succeed.
    NotRun,
    /// Was running when the owner disappeared.
    Interrupted,
}

impl StepRunStatus {
    /// Whether the status is final.
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending | Self::Running)
    }

    /// The stable `snake_case` name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::SpawnFailed => "spawn_failed",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
            Self::NotRun => "not_run",
            Self::Interrupted => "interrupted",
        }
    }
}

impl From<StepStatus> for StepRunStatus {
    fn from(status: StepStatus) -> Self {
        match status {
            StepStatus::Succeeded => Self::Succeeded,
            StepStatus::Failed => Self::Failed,
            StepStatus::SpawnFailed => Self::SpawnFailed,
            StepStatus::TimedOut => Self::TimedOut,
            StepStatus::Cancelled => Self::Cancelled,
            StepStatus::NotRun => Self::NotRun,
        }
    }
}

/// Stored size of a step's two streams.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepLogs {
    /// Standard output.
    pub stdout: LogSummary,
    /// Standard error.
    pub stderr: LogSummary,
}

/// One step of one attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepRun {
    /// 0-based index into the job's commands.
    pub index: usize,
    /// The command, verbatim.
    pub command: String,
    /// Status.
    pub status: StepRunStatus,
    /// Exit code, when the process exited.
    pub exit_code: Option<i32>,
    /// Terminating signal, when killed by one.
    pub signal: Option<i32>,
    /// Why the step could not be spawned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Why the step's output is incomplete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_error: Option<String>,
    /// When the step started.
    pub started_at: Option<DateTime<Utc>>,
    /// When the step ended.
    pub finished_at: Option<DateTime<Utc>>,
    /// Duration in milliseconds.
    pub duration_ms: Option<u64>,
    /// Stored log sizes (after redaction).
    pub logs: StepLogs,
    /// Process group of the running step (Unix), kept only while it runs so
    /// that recovery can report it under `possibly_orphaned`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_group: Option<u32>,
}

impl StepRun {
    fn pending(index: usize, command: &str) -> Self {
        Self {
            index,
            command: command.to_string(),
            status: StepRunStatus::Pending,
            exit_code: None,
            signal: None,
            error: None,
            output_error: None,
            started_at: None,
            finished_at: None,
            duration_ms: None,
            logs: StepLogs::default(),
            process_group: None,
        }
    }

    fn apply_outcome(&mut self, outcome: &StepOutcome, logs: Option<StepLogs>) {
        self.status = outcome.status.into();
        self.exit_code = outcome.exit_code;
        self.signal = outcome.signal;
        self.error.clone_from(&outcome.error);
        self.output_error.clone_from(&outcome.output_error);
        if outcome.status != StepStatus::NotRun {
            let started = timestamp(outcome.started_at);
            self.started_at = Some(self.started_at.unwrap_or(started));
            self.finished_at = Some(timestamp(outcome.started_at + outcome.duration));
            self.duration_ms = Some(millis(outcome.duration));
        }
        if let Some(logs) = logs {
            self.logs = logs;
        }
        self.process_group = None;
    }

    fn finished_event(&self, job: &str, attempt: u32) -> PendingEvent {
        PendingEvent::new(
            RunEventType::StepFinished,
            json!({
                "job": job,
                "attempt": attempt,
                "step": self.index,
                "status": self.status,
                "exit_code": self.exit_code,
                "signal": self.signal,
                "duration_ms": self.duration_ms,
            }),
        )
    }
}

/// One attempt of a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptRun {
    /// 1-based attempt number.
    pub attempt: u32,
    /// `running`, then the attempt's terminal status.
    pub status: JobStatus,
    /// One entry per command.
    pub steps: Vec<StepRun>,
    /// When the attempt started.
    pub started_at: Option<DateTime<Utc>>,
    /// When the attempt ended.
    pub finished_at: Option<DateTime<Utc>>,
    /// Duration in milliseconds.
    pub duration_ms: Option<u64>,
}

/// One job of the run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRun {
    /// Plan key (declaration index).
    pub key: JobKey,
    /// Job name.
    pub name: String,
    /// Stage name.
    pub stage: String,
    /// The job's commands, one step each.
    pub commands: Vec<String>,
    /// Status.
    pub status: JobStatus,
    /// Why the job was skipped.
    pub skip_reason: Option<SkipReason>,
    /// Why the job was blocked.
    pub block_reason: Option<String>,
    /// Succeeded after an unsuccessful attempt.
    pub flaky: bool,
    /// The run this job's result was reused from (#104).
    pub reused_from: Option<RunId>,
    /// Why Ferrous failed around the job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// When the job started.
    pub started_at: Option<DateTime<Utc>>,
    /// When the job ended.
    pub finished_at: Option<DateTime<Utc>>,
    /// Duration in milliseconds.
    pub duration_ms: Option<u64>,
    /// Every attempt, in order.
    pub attempts: Vec<AttemptRun>,
}

impl JobRun {
    /// One attempt by number.
    pub fn attempt(&self, attempt: u32) -> Option<&AttemptRun> {
        self.attempts.iter().find(|a| a.attempt == attempt)
    }

    fn attempt_mut(&mut self, attempt: u32) -> Option<&mut AttemptRun> {
        self.attempts.iter_mut().find(|a| a.attempt == attempt)
    }
}

/// A log excerpt for failure attribution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogExcerpt {
    /// The stream the lines come from.
    pub stream: OutputStream,
    /// 1-based number of the first line within the stored stream.
    pub from_line: u64,
    /// The lines (lossy UTF-8, redacted).
    pub lines: Vec<String>,
}

/// The step a job's failure is attributed to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    /// Job name.
    pub job: String,
    /// Attempt number (the job's last attempt).
    pub attempt: u32,
    /// Step index.
    pub step: usize,
    /// The step's command.
    pub command: String,
    /// The step's status.
    pub status: StepRunStatus,
    /// Exit code.
    pub exit_code: Option<i32>,
    /// Signal.
    pub signal: Option<i32>,
    /// The last lines of the step's log, filled by the application.
    pub excerpt: Option<LogExcerpt>,
}

/// The run-time part of the commit-readiness verdict (#103 adds freshness).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    /// True only when `reasons` is empty.
    pub commit_ready: bool,
    /// Stable reason codes (spec 08, "Commit readiness").
    pub reasons: Vec<String>,
}

/// The process that owns (executes) a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerRecord {
    /// Process ID.
    pub pid: u32,
    /// Host name.
    pub host: String,
    /// When the owner took the run.
    pub started_at: DateTime<Utc>,
}

/// A process group that may have outlived an interrupted run. Recovery never
/// signals it (process IDs are reused); a human checks it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrphanRecord {
    /// Job name.
    pub job: String,
    /// Attempt number.
    pub attempt: u32,
    /// Step index.
    pub step: usize,
    /// The recorded process group ID.
    pub process_group: u32,
}

/// Planned-graph identity and scheduling settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanIdentity {
    /// [`ExecutionPlan::graph_digest`].
    pub graph_digest: String,
    /// The concurrency limit.
    pub max_parallel: usize,
}

/// The host a run executed on (part of the parity record).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInfo {
    /// `std::env::consts::OS`.
    pub os: String,
    /// `std::env::consts::ARCH`.
    pub arch: String,
    /// The shell every step runs under.
    pub shell: String,
}

/// The parity record (spec 08, "Parity contract"). #100 records the engine,
/// host and notes; the environment names and digest, ignored fields and
/// probes are added by #101 (additive, same schema version).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Parity {
    /// The engine.
    pub engine: EngineInfo,
    /// The host.
    pub host: HostInfo,
    /// Parity notes, for example `side_effects_unclassified`.
    pub notes: Vec<String>,
}

/// Event types of `ferrous.run-event/v1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RunEventType {
    /// The run ID was allocated and persisted.
    #[serde(rename = "run.queued")]
    RunQueued,
    /// The coordinator started.
    #[serde(rename = "run.started")]
    RunStarted,
    /// A cancel was requested (at most once per run).
    #[serde(rename = "run.cancel_requested")]
    RunCancelRequested,
    /// The run reached a terminal status.
    #[serde(rename = "run.finished")]
    RunFinished,
    /// Recovery found the owner gone; the run's last event.
    #[serde(rename = "run.interrupted")]
    RunInterrupted,
    /// A job started.
    #[serde(rename = "job.started")]
    JobStarted,
    /// A started job reached a terminal status.
    #[serde(rename = "job.finished")]
    JobFinished,
    /// A job was skipped without starting.
    #[serde(rename = "job.skipped")]
    JobSkipped,
    /// A job was blocked by policy without starting.
    #[serde(rename = "job.blocked")]
    JobBlocked,
    /// An attempt started.
    #[serde(rename = "attempt.started")]
    AttemptStarted,
    /// A step's process was spawned.
    #[serde(rename = "step.started")]
    StepStarted,
    /// A step reached a terminal status.
    #[serde(rename = "step.finished")]
    StepFinished,
    /// A plan warning attached to the run.
    #[serde(rename = "diagnostic")]
    Diagnostic,
}

/// An event a transition caused, before the recorder numbers it.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingEvent {
    /// Event type.
    pub kind: RunEventType,
    /// Event data.
    pub data: Value,
}

impl PendingEvent {
    fn new(kind: RunEventType, data: Value) -> Self {
        Self { kind, data }
    }
}

/// One event of a run's ordered log (`ferrous.run-event/v1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunEventRecord {
    /// Always [`RUN_EVENT_SCHEMA`].
    pub schema: String,
    /// The run.
    pub run_id: RunId,
    /// 1-based, increasing by exactly 1 per event within the run.
    pub seq: u64,
    /// When the event was recorded.
    pub at: DateTime<Utc>,
    /// Event type.
    #[serde(rename = "type")]
    pub kind: RunEventType,
    /// Event data.
    pub data: Value,
}

impl RunEventRecord {
    /// Number a pending event.
    pub fn new(run_id: RunId, seq: u64, at: DateTime<Utc>, event: PendingEvent) -> Self {
        Self {
            schema: RUN_EVENT_SCHEMA.to_string(),
            run_id,
            seq,
            at,
            kind: event.kind,
            data: event.data,
        }
    }
}

/// A transition the run's current state does not allow.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid run transition: {0}")]
pub struct TransitionError(pub String);

/// Everything needed to queue a run.
#[derive(Debug, Clone)]
pub struct NewRun<'a> {
    /// The allocated ID.
    pub run_id: RunId,
    /// The parent of a rerun (#104).
    pub parent_run_id: Option<RunId>,
    /// The plan to execute.
    pub plan: &'a ExecutionPlan,
    /// The concurrency limit.
    pub max_parallel: usize,
    /// The starting client.
    pub caller: Caller,
    /// Source identity at start.
    pub source: SourceIdentity,
    /// Definition identity.
    pub definition: DefinitionIdentity,
    /// The owning process.
    pub owner: OwnerRecord,
    /// Log bounds per stream.
    pub log_limits: OutputLimits,
    /// The runner's shell.
    pub shell: String,
    /// Allocation time.
    pub created_at: DateTime<Utc>,
}

/// The local run aggregate; serialized, the `ferrous.run-result/v1`
/// document.
// `run_id` is the document's field name (spec 08).
#[allow(clippy::struct_field_names)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    schema: String,
    run_id: RunId,
    parent_run_id: Option<RunId>,
    status: RunState,
    mode: RunMode,
    partial: bool,
    created_at: DateTime<Utc>,
    started_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
    duration_ms: Option<u64>,
    caller: Caller,
    engine: EngineInfo,
    source: SourceIdentity,
    definition: DefinitionIdentity,
    plan: PlanIdentity,
    diagnostics: Vec<Diagnostic>,
    jobs: Vec<JobRun>,
    failures: Vec<Failure>,
    flaky_jobs: Vec<String>,
    parity: Parity,
    verdict: Option<Verdict>,
    possibly_orphaned: Vec<OrphanRecord>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    cancel_requested: bool,
    owner: OwnerRecord,
    log_limits: OutputLimits,
}

impl Run {
    /// A queued run for `new.plan`: every job pending. Returns the
    /// `run.queued` event and one `diagnostic` event per plan warning.
    pub fn queue(new: NewRun<'_>) -> (Self, Vec<PendingEvent>) {
        let plan = new.plan;
        let jobs = plan
            .jobs()
            .iter()
            .map(|job| JobRun {
                key: job.key(),
                name: job.name().to_string(),
                stage: job.stage().to_string(),
                commands: job.commands().to_vec(),
                status: JobStatus::Pending,
                skip_reason: None,
                block_reason: None,
                flaky: false,
                reused_from: None,
                error: None,
                started_at: None,
                finished_at: None,
                duration_ms: None,
                attempts: Vec::new(),
            })
            .collect();
        let engine = EngineInfo::current();
        let run = Self {
            schema: RUN_RESULT_SCHEMA.to_string(),
            run_id: new.run_id,
            parent_run_id: new.parent_run_id,
            status: RunState::Queued,
            mode: plan.options().mode,
            partial: plan.is_partial(),
            created_at: new.created_at,
            started_at: None,
            finished_at: None,
            duration_ms: None,
            caller: new.caller,
            engine: engine.clone(),
            source: new.source,
            definition: new.definition,
            plan: PlanIdentity {
                graph_digest: plan.graph_digest(),
                max_parallel: new.max_parallel,
            },
            diagnostics: plan.warnings().to_vec(),
            jobs,
            failures: Vec::new(),
            flaky_jobs: Vec::new(),
            parity: Parity {
                engine,
                host: HostInfo {
                    os: std::env::consts::OS.to_string(),
                    arch: std::env::consts::ARCH.to_string(),
                    shell: new.shell,
                },
                notes: vec!["side_effects_unclassified".to_string()],
            },
            verdict: None,
            possibly_orphaned: Vec::new(),
            error: None,
            cancel_requested: false,
            owner: new.owner,
            log_limits: new.log_limits,
        };
        let mut events = vec![PendingEvent::new(
            RunEventType::RunQueued,
            json!({
                "status": RunState::Queued,
                "caller": run.caller,
                "mode": run.mode,
                "partial": run.partial,
                "definition": run.definition.path,
            }),
        )];
        events.extend(run.diagnostics.iter().map(|d| {
            PendingEvent::new(
                RunEventType::Diagnostic,
                serde_json::to_value(d).unwrap_or(Value::Null),
            )
        }));
        (run, events)
    }

    /// The run ID.
    pub fn run_id(&self) -> RunId {
        self.run_id
    }
    /// The parent of a rerun.
    pub fn parent_run_id(&self) -> Option<RunId> {
        self.parent_run_id
    }
    /// Current status.
    pub fn status(&self) -> RunState {
        self.status
    }
    /// Run mode.
    pub fn mode(&self) -> RunMode {
        self.mode
    }
    /// Whether a selection left jobs out.
    pub fn is_partial(&self) -> bool {
        self.partial
    }
    /// Allocation time.
    pub fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }
    /// When the coordinator started.
    pub fn started_at(&self) -> Option<DateTime<Utc>> {
        self.started_at
    }
    /// When the run became terminal.
    pub fn finished_at(&self) -> Option<DateTime<Utc>> {
        self.finished_at
    }
    /// The starting client.
    pub fn caller(&self) -> Caller {
        self.caller
    }
    /// Source identity.
    pub fn source(&self) -> &SourceIdentity {
        &self.source
    }
    /// Definition identity.
    pub fn definition(&self) -> &DefinitionIdentity {
        &self.definition
    }
    /// Plan identity.
    pub fn plan(&self) -> &PlanIdentity {
        &self.plan
    }
    /// Plan warnings.
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }
    /// Every job, in declaration order.
    pub fn jobs(&self) -> &[JobRun] {
        &self.jobs
    }
    /// One job by name.
    pub fn job(&self, name: &str) -> Option<&JobRun> {
        self.jobs.iter().find(|j| j.name == name)
    }
    /// Failure attribution (filled when the run ends).
    pub fn failures(&self) -> &[Failure] {
        &self.failures
    }
    /// Jobs that succeeded only after a retry.
    pub fn flaky_jobs(&self) -> &[String] {
        &self.flaky_jobs
    }
    /// The parity record.
    pub fn parity(&self) -> &Parity {
        &self.parity
    }
    /// The verdict (set when the run ends).
    pub fn verdict(&self) -> Option<&Verdict> {
        self.verdict.as_ref()
    }
    /// Process groups that may have outlived an interrupted run.
    pub fn possibly_orphaned(&self) -> &[OrphanRecord] {
        &self.possibly_orphaned
    }
    /// Why the run ended `error`.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
    /// Whether a cancel was requested.
    pub fn cancel_requested(&self) -> bool {
        self.cancel_requested
    }
    /// The owning process.
    pub fn owner(&self) -> &OwnerRecord {
        &self.owner
    }
    /// Log bounds per stream.
    pub fn log_limits(&self) -> OutputLimits {
        self.log_limits
    }

    /// The step of `job`'s `attempt` at `step`.
    pub fn step(&self, job: &str, attempt: u32, step: usize) -> Option<&StepRun> {
        self.job(job)?.attempt(attempt)?.steps.get(step)
    }

    fn job_mut(&mut self, key: JobKey) -> Result<&mut JobRun, TransitionError> {
        self.jobs
            .get_mut(key.0)
            .filter(|j| j.key == key)
            .ok_or_else(|| TransitionError(format!("unknown job key {key}")))
    }

    fn job_by_name_mut(&mut self, name: &str) -> Result<&mut JobRun, TransitionError> {
        self.jobs
            .iter_mut()
            .find(|j| j.name == name)
            .ok_or_else(|| TransitionError(format!("unknown job '{name}'")))
    }

    fn require_active(&self, what: &str) -> Result<(), TransitionError> {
        if self.status.is_terminal() {
            Err(TransitionError(format!(
                "{what} after the run ended {}",
                self.status
            )))
        } else {
            Ok(())
        }
    }

    /// The coordinator passed its run-level checks: `queued` → `running`.
    ///
    /// # Errors
    ///
    /// The run is not queued.
    pub fn start(&mut self, at: DateTime<Utc>) -> Result<Vec<PendingEvent>, TransitionError> {
        if self.status != RunState::Queued {
            return Err(TransitionError(format!("start a {} run", self.status)));
        }
        self.status = RunState::Running;
        self.started_at = Some(at);
        Ok(vec![PendingEvent::new(
            RunEventType::RunStarted,
            json!({ "status": RunState::Running }),
        )])
    }

    /// A job's first attempt is about to start.
    ///
    /// # Errors
    ///
    /// The run is not running, or the job is not pending.
    pub fn start_job(
        &mut self,
        key: JobKey,
        at: DateTime<Utc>,
    ) -> Result<Vec<PendingEvent>, TransitionError> {
        if self.status != RunState::Running {
            return Err(TransitionError(format!(
                "start a job of a {} run",
                self.status
            )));
        }
        let job = self.job_mut(key)?;
        if job.status != JobStatus::Pending {
            return Err(TransitionError(format!(
                "start job '{}' that is {}",
                job.name, job.status
            )));
        }
        job.status = JobStatus::Running;
        job.started_at = Some(at);
        Ok(vec![PendingEvent::new(
            RunEventType::JobStarted,
            json!({ "job": job.name, "stage": job.stage }),
        )])
    }

    /// An attempt of a running job is about to start; its steps are pending.
    ///
    /// # Errors
    ///
    /// The job is not running or the attempt number is out of sequence.
    pub fn start_attempt(
        &mut self,
        key: JobKey,
        attempt: u32,
        at: DateTime<Utc>,
    ) -> Result<Vec<PendingEvent>, TransitionError> {
        self.require_active("start an attempt")?;
        let job = self.job_mut(key)?;
        let expected = u32::try_from(job.attempts.len()).unwrap_or(u32::MAX) + 1;
        if job.status != JobStatus::Running || attempt != expected {
            return Err(TransitionError(format!(
                "start attempt {attempt} of job '{}' ({}, expected attempt {expected})",
                job.name, job.status
            )));
        }
        if job
            .attempts
            .last()
            .is_some_and(|a| a.status == JobStatus::Running)
        {
            return Err(TransitionError(format!(
                "start attempt {attempt} of job '{}' while the previous one runs",
                job.name
            )));
        }
        let steps = job
            .commands
            .iter()
            .enumerate()
            .map(|(index, command)| StepRun::pending(index, command))
            .collect();
        job.attempts.push(AttemptRun {
            attempt,
            status: JobStatus::Running,
            steps,
            started_at: Some(at),
            finished_at: None,
            duration_ms: None,
        });
        Ok(vec![PendingEvent::new(
            RunEventType::AttemptStarted,
            json!({ "job": job.name, "attempt": attempt }),
        )])
    }

    /// A step's process was spawned: `pending` → `running`.
    ///
    /// # Errors
    ///
    /// The attempt is not running or the step is not pending.
    pub fn start_step(
        &mut self,
        job: &str,
        attempt: u32,
        step: usize,
        process_group: Option<u32>,
        at: DateTime<Utc>,
    ) -> Result<Vec<PendingEvent>, TransitionError> {
        self.require_active("start a step")?;
        let job_run = self.job_by_name_mut(job)?;
        let name = job_run.name.clone();
        let attempt_run = running_attempt(job_run, attempt)?;
        let step_run = attempt_run
            .steps
            .get_mut(step)
            .ok_or_else(|| TransitionError(format!("unknown step {step} of job '{name}'")))?;
        if step_run.status != StepRunStatus::Pending {
            return Err(TransitionError(format!(
                "start step {step} of job '{name}' that is {}",
                step_run.status.as_str()
            )));
        }
        step_run.status = StepRunStatus::Running;
        step_run.started_at = Some(at);
        step_run.process_group = process_group;
        Ok(vec![PendingEvent::new(
            RunEventType::StepStarted,
            json!({
                "job": name,
                "attempt": attempt,
                "step": step,
                "command": step_run.command,
            }),
        )])
    }

    /// A step ended with `outcome`; `logs` are the stored (redacted) sizes.
    /// A step that is already terminal is left unchanged (no event).
    ///
    /// # Errors
    ///
    /// The attempt is not running or the step is unknown.
    pub fn finish_step(
        &mut self,
        job: &str,
        attempt: u32,
        outcome: &StepOutcome,
        logs: StepLogs,
    ) -> Result<Vec<PendingEvent>, TransitionError> {
        self.require_active("finish a step")?;
        let job_run = self.job_by_name_mut(job)?;
        let name = job_run.name.clone();
        let attempt_run = running_attempt(job_run, attempt)?;
        let step_run = attempt_run.steps.get_mut(outcome.index).ok_or_else(|| {
            TransitionError(format!("unknown step {} of job '{name}'", outcome.index))
        })?;
        if step_run.status.is_terminal() {
            return Ok(Vec::new());
        }
        step_run.apply_outcome(outcome, Some(logs));
        Ok(vec![step_run.finished_event(&name, attempt)])
    }

    /// An attempt ended. Steps not finished yet take their outcome from it
    /// (with a `step.finished` event each); the attempt takes its status.
    ///
    /// # Errors
    ///
    /// The attempt is not running.
    pub fn finish_attempt(
        &mut self,
        key: JobKey,
        outcome: &AttemptOutcome,
        at: DateTime<Utc>,
    ) -> Result<Vec<PendingEvent>, TransitionError> {
        self.require_active("finish an attempt")?;
        let job = self.job_mut(key)?;
        let name = job.name.clone();
        let attempt_run = running_attempt(job, outcome.attempt)?;
        let mut events = Vec::new();
        for step in &outcome.steps {
            if let Some(step_run) = attempt_run.steps.get_mut(step.index) {
                if !step_run.status.is_terminal() {
                    step_run.apply_outcome(step, None);
                    events.push(step_run.finished_event(&name, outcome.attempt));
                }
            }
        }
        // A step the outcome does not mention never ran.
        for step_run in &mut attempt_run.steps {
            if !step_run.status.is_terminal() {
                step_run.status = StepRunStatus::NotRun;
                step_run.process_group = None;
                events.push(step_run.finished_event(&name, outcome.attempt));
            }
        }
        attempt_run.status = JobStatus::of_attempt(outcome.status);
        attempt_run.finished_at = Some(at);
        attempt_run.duration_ms = Some(millis(outcome.duration));
        Ok(events)
    }

    /// A job reached its terminal state (skipped and blocked jobs included).
    ///
    /// # Errors
    ///
    /// The job is already terminal, or the outcome is not terminal.
    pub fn finish_job(
        &mut self,
        outcome: &JobOutcome,
        at: DateTime<Utc>,
    ) -> Result<Vec<PendingEvent>, TransitionError> {
        self.require_active("finish a job")?;
        if !outcome.status.is_terminal() || outcome.status == JobStatus::Interrupted {
            return Err(TransitionError(format!(
                "job '{}' finished with status {}",
                outcome.name, outcome.status
            )));
        }
        let job = self.job_mut(outcome.key)?;
        if job.status.is_terminal() {
            return Err(TransitionError(format!(
                "finish job '{}' that is already {}",
                job.name, job.status
            )));
        }
        let mut events = Vec::new();
        // Attempts the job made that were not reported finished (a task that
        // panicked) end with the job's status.
        for attempt in &mut job.attempts {
            if attempt.status == JobStatus::Running {
                attempt.status = outcome.status;
                attempt.finished_at = Some(at);
                for step in &mut attempt.steps {
                    if !step.status.is_terminal() {
                        step.status = StepRunStatus::NotRun;
                        step.process_group = None;
                        events.push(step.finished_event(&job.name, attempt.attempt));
                    }
                }
            }
        }
        job.status = outcome.status;
        job.skip_reason = outcome.skip_reason;
        job.block_reason.clone_from(&outcome.block_reason);
        job.flaky = outcome.flaky;
        job.error.clone_from(&outcome.error);
        job.finished_at = Some(at);
        if let Some(started) = outcome.started_at {
            job.started_at = Some(job.started_at.unwrap_or_else(|| timestamp(started)));
            job.duration_ms = Some(millis(outcome.duration));
        }
        let (kind, data) = match outcome.status {
            JobStatus::Skipped => (
                RunEventType::JobSkipped,
                json!({ "job": job.name, "status": job.status, "skip_reason": job.skip_reason }),
            ),
            JobStatus::Blocked => (
                RunEventType::JobBlocked,
                json!({ "job": job.name, "status": job.status, "block_reason": job.block_reason }),
            ),
            _ => (
                RunEventType::JobFinished,
                json!({
                    "job": job.name,
                    "status": job.status,
                    "skip_reason": job.skip_reason,
                    "block_reason": job.block_reason,
                    "flaky": job.flaky,
                    "duration_ms": job.duration_ms,
                }),
            ),
        };
        events.push(PendingEvent::new(kind, data));
        Ok(events)
    }

    /// Record a cancel request. Idempotent: a repeated request, or one on a
    /// terminal run, records nothing.
    pub fn request_cancel(&mut self) -> Vec<PendingEvent> {
        if self.cancel_requested || self.status.is_terminal() {
            return Vec::new();
        }
        self.cancel_requested = true;
        vec![PendingEvent::new(
            RunEventType::RunCancelRequested,
            json!({}),
        )]
    }

    /// Every job is terminal and the scheduler derived `status`.
    ///
    /// `verdict` is the required-job verdict for that status;
    /// `digest_at_finish` the source digest now (`None` when it could not be
    /// computed, which counts as changed). Builds the failure attribution
    /// (without excerpts; see [`Run::set_failure_excerpt`]) and the flaky
    /// list.
    ///
    /// # Errors
    ///
    /// The run is not running, or a job is not terminal.
    pub fn finish(
        &mut self,
        status: RunStatus,
        verdict: &RequiredJobsVerdict,
        digest_at_finish: Option<String>,
        at: DateTime<Utc>,
    ) -> Result<Vec<PendingEvent>, TransitionError> {
        if self.status != RunState::Running {
            return Err(TransitionError(format!("finish a {} run", self.status)));
        }
        if let Some(job) = self.jobs.iter().find(|j| !j.status.is_terminal()) {
            return Err(TransitionError(format!(
                "finish the run while job '{}' is {}",
                job.name, job.status
            )));
        }
        self.source.changed_during_run =
            digest_at_finish.as_deref() != Some(self.source.digest.as_str());
        self.source.digest_at_finish = digest_at_finish;
        let mut reasons = verdict.reasons.clone();
        if self.source.changed_during_run {
            reasons.push("source_changed_during_run".to_string());
        }
        self.verdict = Some(Verdict {
            commit_ready: reasons.is_empty(),
            reasons,
        });
        self.status = status.into();
        self.end(at);
        Ok(vec![self.finished_event()])
    }

    /// Ferrous could not continue (`error`, the highest-precedence status):
    /// running steps become `interrupted`, running jobs and attempts `error`,
    /// pending jobs `skipped` with `run_cancelled`.
    ///
    /// Allowed from any state but `interrupted` and `error`, including a
    /// terminal status that could not be persisted (a failed final write):
    /// `error` takes precedence over every other terminal status.
    pub fn fail(&mut self, reason: impl Into<String>, at: DateTime<Utc>) -> Vec<PendingEvent> {
        if self.status == RunState::Error {
            // The coordinator already ended the run `error` (an observer
            // failure); record why, which it could not know. The snapshot
            // carries it; no event is appended.
            self.error.get_or_insert_with(|| reason.into());
            return Vec::new();
        }
        if self.status == RunState::Interrupted {
            return Vec::new();
        }
        let mut events = self.close_open_work(JobStatus::Error, StepRunStatus::Interrupted, at);
        self.error = Some(reason.into());
        self.status = RunState::Error;
        let mut reasons = vec![format!("run_status:{}", RunState::Error)];
        if let Some(previous) = self.verdict.take() {
            reasons.extend(
                previous
                    .reasons
                    .into_iter()
                    .filter(|r| !r.starts_with("run_status:")),
            );
        }
        self.verdict = Some(Verdict {
            commit_ready: false,
            reasons,
        });
        self.end(at);
        events.push(self.finished_event());
        events
    }

    /// The owning process disappeared (recovery): running steps, attempts
    /// and jobs become `interrupted`, pending jobs `skipped` with
    /// `run_cancelled`, the run `interrupted`; the recorded process groups of
    /// running steps are listed under `possibly_orphaned`. `run.interrupted`
    /// is the last event.
    ///
    /// # Errors
    ///
    /// The run is already terminal.
    pub fn interrupt(&mut self, at: DateTime<Utc>) -> Result<Vec<PendingEvent>, TransitionError> {
        self.require_active("interrupt the run")?;
        for job in &self.jobs {
            for attempt in &job.attempts {
                for step in &attempt.steps {
                    if let (StepRunStatus::Running, Some(group)) = (step.status, step.process_group)
                    {
                        self.possibly_orphaned.push(OrphanRecord {
                            job: job.name.clone(),
                            attempt: attempt.attempt,
                            step: step.index,
                            process_group: group,
                        });
                    }
                }
            }
        }
        let mut events =
            self.close_open_work(JobStatus::Interrupted, StepRunStatus::Interrupted, at);
        self.status = RunState::Interrupted;
        self.verdict = Some(Verdict {
            commit_ready: false,
            reasons: vec![format!("run_status:{}", RunState::Interrupted)],
        });
        self.end(at);
        events.push(PendingEvent::new(
            RunEventType::RunInterrupted,
            json!({
                "status": RunState::Interrupted,
                "possibly_orphaned": self.possibly_orphaned,
            }),
        ));
        Ok(events)
    }

    /// Attach the log excerpt of failure `index`.
    pub fn set_failure_excerpt(&mut self, index: usize, excerpt: LogExcerpt) {
        if let Some(failure) = self.failures.get_mut(index) {
            failure.excerpt = Some(excerpt);
        }
    }

    /// End running work with `job_status` / `step_status` and skip pending
    /// jobs.
    fn close_open_work(
        &mut self,
        job_status: JobStatus,
        step_status: StepRunStatus,
        at: DateTime<Utc>,
    ) -> Vec<PendingEvent> {
        let mut events = Vec::new();
        for job in &mut self.jobs {
            match job.status {
                JobStatus::Running => {
                    for attempt in &mut job.attempts {
                        if attempt.status != JobStatus::Running {
                            continue;
                        }
                        for step in &mut attempt.steps {
                            match step.status {
                                StepRunStatus::Running => step.status = step_status,
                                StepRunStatus::Pending => step.status = StepRunStatus::NotRun,
                                _ => continue,
                            }
                            step.finished_at = Some(at);
                            step.process_group = None;
                            events.push(step.finished_event(&job.name, attempt.attempt));
                        }
                        attempt.status = job_status;
                        attempt.finished_at = Some(at);
                    }
                    job.status = job_status;
                    job.finished_at = Some(at);
                    events.push(PendingEvent::new(
                        RunEventType::JobFinished,
                        json!({
                            "job": job.name,
                            "status": job.status,
                            "skip_reason": null,
                            "block_reason": null,
                            "flaky": false,
                            "duration_ms": null,
                        }),
                    ));
                }
                JobStatus::Pending => {
                    job.status = JobStatus::Skipped;
                    job.skip_reason = Some(SkipReason::RunCancelled);
                    job.finished_at = Some(at);
                    events.push(PendingEvent::new(
                        RunEventType::JobSkipped,
                        json!({
                            "job": job.name,
                            "status": job.status,
                            "skip_reason": job.skip_reason,
                        }),
                    ));
                }
                _ => {}
            }
        }
        events
    }

    fn end(&mut self, at: DateTime<Utc>) {
        self.finished_at = Some(at);
        let since = self.started_at.unwrap_or(self.created_at);
        self.duration_ms = Some(u64::try_from((at - since).num_milliseconds()).unwrap_or(0));
        self.flaky_jobs = self
            .jobs
            .iter()
            .filter(|j| j.flaky)
            .map(|j| j.name.clone())
            .collect();
        // Recomputed (a failed final write ends a finished run `error`);
        // excerpts already attached to the same step are kept.
        let previous = std::mem::take(&mut self.failures);
        self.failures = self
            .jobs
            .iter()
            .filter_map(failure_of)
            .map(|mut failure| {
                failure.excerpt = previous
                    .iter()
                    .find(|p| {
                        p.job == failure.job
                            && p.attempt == failure.attempt
                            && p.step == failure.step
                    })
                    .and_then(|p| p.excerpt.clone());
                failure
            })
            .collect();
    }

    fn finished_event(&self) -> PendingEvent {
        PendingEvent::new(
            RunEventType::RunFinished,
            json!({ "status": self.status, "verdict": self.verdict, "error": self.error }),
        )
    }
}

fn running_attempt(job: &mut JobRun, attempt: u32) -> Result<&mut AttemptRun, TransitionError> {
    let name = job.name.clone();
    match job.attempt_mut(attempt) {
        Some(run) if run.status == JobStatus::Running => Ok(run),
        Some(run) => Err(TransitionError(format!(
            "attempt {attempt} of job '{name}' is already {}",
            run.status
        ))),
        None => Err(TransitionError(format!(
            "attempt {attempt} of job '{name}' was never started"
        ))),
    }
}

/// The failure attributed to `job`: the first step of its last attempt that
/// did not succeed, for jobs that ended `failed`, `timed_out`, `cancelled`,
/// `interrupted` (or `error` with such a step).
fn failure_of(job: &JobRun) -> Option<Failure> {
    if !matches!(
        job.status,
        JobStatus::Failed
            | JobStatus::TimedOut
            | JobStatus::Cancelled
            | JobStatus::Interrupted
            | JobStatus::Error
    ) {
        return None;
    }
    let attempt = job.attempts.last()?;
    let step = attempt.steps.iter().find(|s| {
        !matches!(
            s.status,
            StepRunStatus::Succeeded | StepRunStatus::NotRun | StepRunStatus::Pending
        )
    })?;
    Some(Failure {
        job: job.name.clone(),
        attempt: attempt.attempt,
        step: step.index,
        command: step.command.clone(),
        status: step.status,
        exit_code: step.exit_code,
        signal: step.signal,
        excerpt: None,
    })
}

/// RFC 3339 UTC timestamp of a system time.
pub fn timestamp(time: SystemTime) -> DateTime<Utc> {
    DateTime::<Utc>::from(time)
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::execution::attempt::AttemptStatus;
    use crate::domain::execution::identity::Vcs;
    use crate::domain::execution::plan::PlanOptions;
    use crate::domain::execution::scheduling::required_jobs_verdict;
    use crate::domain::value_objects::pipeline_config::{Job, PipelineConfig, Stage, Trigger};

    fn plan() -> ExecutionPlan {
        let mut build = Job::new("build".into());
        build.commands = vec!["make".into(), "make test".into()];
        let mut lint = Job::new("lint".into());
        lint.commands = vec!["lint".into()];
        let config = PipelineConfig::new(
            vec![
                Stage::new("build".into(), vec![build]),
                Stage::new("check".into(), vec![lint]),
            ],
            vec![Trigger::Manual],
        );
        ExecutionPlan::build(&config, &PlanOptions::default()).unwrap()
    }

    fn now() -> DateTime<Utc> {
        Utc::now()
    }

    fn queued(plan: &ExecutionPlan) -> Run {
        let (run, events) = Run::queue(NewRun {
            run_id: RunId::new_random(),
            parent_run_id: None,
            plan,
            max_parallel: 2,
            caller: Caller::Cli,
            source: SourceIdentity {
                workspace_root: "/ws".into(),
                vcs: Vcs::None,
                head: None,
                branch: None,
                dirty: true,
                digest: "sha256:aa".into(),
                digest_at_finish: None,
                changed_during_run: false,
            },
            definition: DefinitionIdentity {
                path: "p.yaml".into(),
                file_digest: "sha256:bb".into(),
                ir_digest: "sha256:cc".into(),
            },
            owner: OwnerRecord {
                pid: 1,
                host: "h".into(),
                started_at: now(),
            },
            log_limits: OutputLimits::default(),
            shell: "/bin/sh".into(),
            created_at: now(),
        });
        assert_eq!(events[0].kind, RunEventType::RunQueued);
        run
    }

    fn step(index: usize, status: StepStatus, code: Option<i32>) -> StepOutcome {
        let mut outcome = StepOutcome::not_started(index, "cmd", status);
        outcome.exit_code = code;
        outcome
    }

    #[test]
    fn run_ids_render_lower_case_hyphenated() {
        let id = RunId::parse("0F8C1B0E-6C1E-4C4B-9F3A-2A7E0F5D9B11").unwrap();
        assert_eq!(id.to_string(), "0f8c1b0e-6c1e-4c4b-9f3a-2a7e0f5d9b11");
        assert_eq!(
            serde_json::to_string(&id).unwrap(),
            "\"0f8c1b0e-6c1e-4c4b-9f3a-2a7e0f5d9b11\""
        );
        assert!(RunId::parse("nope").is_none());
    }

    #[test]
    fn a_run_follows_actual_outcomes_to_failed_with_attribution() {
        let plan = plan();
        let mut run = queued(&plan);
        let build = plan.job_by_name("build").unwrap();
        let lint = plan.job_by_name("lint").unwrap();
        assert!(run.start_job(build.key(), now()).is_err(), "not started");
        run.start(now()).unwrap();
        run.start_job(build.key(), now()).unwrap();
        run.start_attempt(build.key(), 1, now()).unwrap();
        let events = run.start_step("build", 1, 0, Some(4242), now()).unwrap();
        assert_eq!(events[0].kind, RunEventType::StepStarted);
        assert_eq!(run.step("build", 1, 0).unwrap().process_group, Some(4242));
        run.finish_step(
            "build",
            1,
            &step(0, StepStatus::Succeeded, Some(0)),
            StepLogs::default(),
        )
        .unwrap();
        run.start_step("build", 1, 1, None, now()).unwrap();
        let attempt = AttemptOutcome {
            job: "build".into(),
            attempt: 1,
            status: AttemptStatus::Failed,
            steps: vec![
                step(0, StepStatus::Succeeded, Some(0)),
                step(1, StepStatus::Failed, Some(2)),
            ],
            started_at: SystemTime::now(),
            duration: Duration::from_millis(5),
        };
        let events = run.finish_attempt(build.key(), &attempt, now()).unwrap();
        assert_eq!(events.len(), 1, "only the unfinished step");
        assert_eq!(events[0].data["status"], "failed");
        let outcome =
            JobOutcome::from_attempts(build, vec![attempt], SystemTime::now(), Duration::ZERO);
        run.finish_job(&outcome, now()).unwrap();
        assert!(run.finish_job(&outcome, now()).is_err(), "terminal stays");
        let skipped = JobOutcome::skipped(lint, SkipReason::DependencyFailed);
        let events = run.finish_job(&skipped, now()).unwrap();
        assert_eq!(events[0].kind, RunEventType::JobSkipped);

        let jobs = vec![outcome, skipped];
        let verdict = required_jobs_verdict(&plan, &jobs, RunStatus::Failed);
        run.finish(RunStatus::Failed, &verdict, Some("sha256:aa".into()), now())
            .unwrap();
        assert_eq!(run.status(), RunState::Failed);
        assert!(!run.source().changed_during_run);
        assert_eq!(run.failures().len(), 1);
        assert_eq!(run.failures()[0].step, 1);
        assert_eq!(run.failures()[0].exit_code, Some(2));
        let verdict = run.verdict().unwrap();
        assert!(!verdict.commit_ready);
        assert!(verdict.reasons.contains(&"job_failed:build".to_string()));
        assert!(run.start_job(lint.key(), now()).is_err());
        assert!(run.request_cancel().is_empty(), "terminal run");

        // A failed final write ends the run `error`; the attribution and its
        // excerpt survive.
        let excerpt = LogExcerpt {
            stream: OutputStream::Stderr,
            from_line: 3,
            lines: vec!["boom".into()],
        };
        run.set_failure_excerpt(0, excerpt.clone());
        run.fail("final state write failed", now());
        assert_eq!(run.status(), RunState::Error);
        assert_eq!(run.failures().len(), 1);
        assert_eq!(run.failures()[0].excerpt, Some(excerpt));
    }

    #[test]
    fn a_changed_source_is_never_commit_ready() {
        let plan = plan();
        let mut run = queued(&plan);
        run.start(now()).unwrap();
        let jobs: Vec<_> = plan
            .jobs()
            .iter()
            .map(|j| JobOutcome::skipped(j, SkipReason::ConditionFalse))
            .collect();
        for job in &jobs {
            run.finish_job(job, now()).unwrap();
        }
        let verdict = required_jobs_verdict(&plan, &jobs, RunStatus::Succeeded);
        run.finish(
            RunStatus::Succeeded,
            &verdict,
            Some("sha256:zz".into()),
            now(),
        )
        .unwrap();
        assert!(run.source().changed_during_run);
        assert_eq!(
            run.verdict().unwrap().reasons,
            ["source_changed_during_run"]
        );
    }

    #[test]
    fn cancel_requests_are_recorded_once() {
        let plan = plan();
        let mut run = queued(&plan);
        assert_eq!(run.request_cancel().len(), 1);
        assert_eq!(run.request_cancel(), Vec::new());
        assert!(run.cancel_requested());
    }

    #[test]
    fn interruption_closes_open_work_and_lists_process_groups() {
        let plan = plan();
        let mut run = queued(&plan);
        let build = plan.job_by_name("build").unwrap();
        run.start(now()).unwrap();
        run.start_job(build.key(), now()).unwrap();
        run.start_attempt(build.key(), 1, now()).unwrap();
        run.start_step("build", 1, 0, Some(777), now()).unwrap();
        let events = run.interrupt(now()).unwrap();
        let kinds: Vec<_> = events.iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            [
                RunEventType::StepFinished,
                RunEventType::StepFinished,
                RunEventType::JobFinished,
                RunEventType::JobSkipped,
                RunEventType::RunInterrupted,
            ]
        );
        assert_eq!(run.status(), RunState::Interrupted);
        let job = run.job("build").unwrap();
        assert_eq!(job.status, JobStatus::Interrupted);
        assert_eq!(job.attempts[0].steps[0].status, StepRunStatus::Interrupted);
        assert_eq!(job.attempts[0].steps[1].status, StepRunStatus::NotRun);
        assert_eq!(
            run.job("lint").unwrap().skip_reason,
            Some(SkipReason::RunCancelled)
        );
        assert_eq!(run.possibly_orphaned()[0].process_group, 777);
        assert_eq!(run.failures()[0].status, StepRunStatus::Interrupted);
        assert!(run.interrupt(now()).is_err(), "terminal");
        assert!(run.fail("late", now()).is_empty(), "interrupted stays");
    }

    #[test]
    fn error_takes_precedence_over_an_unpersisted_terminal_status() {
        let plan = plan();
        let mut run = queued(&plan);
        run.start(now()).unwrap();
        let jobs: Vec<_> = plan
            .jobs()
            .iter()
            .map(|j| JobOutcome::skipped(j, SkipReason::ConditionFalse))
            .collect();
        for job in &jobs {
            run.finish_job(job, now()).unwrap();
        }
        let verdict = required_jobs_verdict(&plan, &jobs, RunStatus::Succeeded);
        run.finish(
            RunStatus::Succeeded,
            &verdict,
            Some("sha256:aa".into()),
            now(),
        )
        .unwrap();
        let events = run.fail("final state write failed", now());
        assert_eq!(events.last().unwrap().kind, RunEventType::RunFinished);
        assert_eq!(run.status(), RunState::Error);
        assert_eq!(run.error(), Some("final state write failed"));
        assert!(!run.verdict().unwrap().commit_ready);
    }

    #[test]
    fn a_run_the_coordinator_ended_error_records_the_reason() {
        let plan = plan();
        let mut run = queued(&plan);
        run.start(now()).unwrap();
        let jobs: Vec<_> = plan
            .jobs()
            .iter()
            .map(|j| JobOutcome::skipped(j, SkipReason::ConditionFalse))
            .collect();
        for job in &jobs {
            run.finish_job(job, now()).unwrap();
        }
        let verdict = required_jobs_verdict(&plan, &jobs, RunStatus::Error);
        run.finish(RunStatus::Error, &verdict, Some("sha256:aa".into()), now())
            .unwrap();
        assert_eq!(run.error(), None, "the coordinator cannot know why");
        assert_eq!(run.fail("state write failed", now()), Vec::new());
        assert_eq!(run.error(), Some("state write failed"));
        assert_eq!(run.fail("later", now()), Vec::new());
        assert_eq!(run.error(), Some("state write failed"), "the first wins");
    }

    #[test]
    fn the_document_round_trips_with_its_schema() {
        let plan = plan();
        let run = queued(&plan);
        let value = serde_json::to_value(&run).unwrap();
        assert_eq!(value["schema"], RUN_RESULT_SCHEMA);
        assert_eq!(value["status"], "queued");
        assert_eq!(value["jobs"][0]["status"], "pending");
        assert!(value["plan"]["graph_digest"]
            .as_str()
            .unwrap()
            .starts_with("sha256:"));
        let back: Run = serde_json::from_value(value).unwrap();
        assert_eq!(back, run);
    }
}
