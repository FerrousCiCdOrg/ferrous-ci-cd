//! Local execution domain model (spec 08, "Local Execution Contract").
//!
//! This module holds the host-runner part of the contract (#98):
//!
//! - [`ports::CommandRunner`], the port an infrastructure adapter implements to
//!   spawn one step (`/bin/sh -c '<command>'`) and report its outcome;
//! - the step types it exchanges ([`step`]), the output stream contract
//!   ([`output`]) and the cancellation signal ([`cancel`]);
//! - the checks that reject a job before anything is spawned ([`preflight`]);
//! - [`attempt::run_attempt`], the domain service that runs a job attempt's
//!   steps sequentially and stops at the first step that does not succeed.
//!
//! On top of it, the scheduler part (#99):
//!
//! - [`plan::ExecutionPlan`], built only by its validating constructor, with
//!   the dependency semantics (stage barriers, sequential chaining, `needs`)
//!   and a deterministic topological order;
//! - [`diagnostic`], the structured plan diagnostics;
//! - [`scheduling`], the condition, skip, retry, status and required-job
//!   verdict rules the application coordinator applies;
//! - [`observer`] and [`ports::ExecutionObserver`], through which the
//!   coordinator reports every transition without persisting anything.
//!
//! The run state part (#100):
//!
//! - [`run::Run`], the Run > Job > Attempt > Step aggregate and, serialized,
//!   the `ferrous.run-result/v1` document, with its ordered
//!   `ferrous.run-event/v1` events;
//! - [`identity`], the source, definition and engine identity;
//! - [`redaction`], secret redaction of output streams and documents;
//! - [`store`] and the ports [`ports::RunRepository`], [`ports::RunWriter`]
//!   and [`ports::WorkspaceInspector`].
//!
//! The policy types of spec 08 belong to #101 and are added next to these
//! modules.
//!
//! Host execution is not a sandbox: the working-directory checks catch
//! misconfigured definitions, they do not confine what a command does.

pub mod attempt;
pub mod cancel;
pub mod diagnostic;
pub mod identity;
pub mod observer;
pub mod output;
pub mod plan;
pub mod ports;
pub mod preflight;
pub mod redaction;
pub mod run;
pub mod scheduling;
pub mod step;
pub mod store;

pub use attempt::{run_attempt, AttemptOutcome, AttemptStatus, STEP_ENV};
pub use cancel::{CancelLevel, CancellationToken};
pub use diagnostic::{Diagnostic, DiagnosticKind, PlanRejected, Severity};
pub use identity::{DefinitionIdentity, EngineInfo, SourceIdentity, Vcs};
pub use observer::{ExecutionEvent, InMemoryObserver, NoopObserver, ObserverError};
pub use output::{
    BoundedLog, BoundedOutput, DiscardOutput, OutputChunk, OutputSink, OutputSinkError,
    OutputStream, StepEnd, StepStart,
};
pub use plan::{
    ExecutionPlan, JobCondition, JobKey, PlanOptions, PlannedJob, RunEvent, RunMode,
    StatusCondition,
};
pub use ports::{
    CommandRunner, ExecutionObserver, RunRepository, RunWriter, WorkspaceInspectionError,
    WorkspaceInspector,
};
pub use preflight::{AttemptRequest, ExecutionOptions, PreflightRejection, DEFAULT_SHELL};
pub use redaction::{Redactor, SecretTooShort, StreamRedactor};
pub use run::{
    Caller, JobRun, NewRun, OwnerRecord, PendingEvent, Run, RunEventRecord, RunEventType, RunId,
    RunState, StepLogs, StepRun, StepRunStatus, TransitionError,
};
pub use scheduling::{
    attempt_environment, decide_start, derive_run_status, required_jobs_verdict, should_retry,
    JobOutcome, JobStatus, RequiredJobsVerdict, RunStatus, SkipReason, StartDecision,
};
pub use step::{LogSummary, OutputLimits, StepOutcome, StepRequest, StepStatus};
pub use store::{
    EventPage, LogKey, LogRange, LogSlice, LogSliceRequest, RunReference, RunStoreError, StoredRun,
};
