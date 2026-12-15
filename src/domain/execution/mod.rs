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
//! The plan, scheduler, run aggregate and policy types of spec 08 belong to
//! other leaves (#99, #100, #101) and are added next to these modules.
//!
//! Host execution is not a sandbox: the working-directory checks catch
//! misconfigured definitions, they do not confine what a command does.

pub mod attempt;
pub mod cancel;
pub mod output;
pub mod ports;
pub mod preflight;
pub mod step;

pub use attempt::{run_attempt, AttemptOutcome, AttemptStatus, STEP_ENV};
pub use cancel::{CancelLevel, CancellationToken};
pub use output::{
    BoundedLog, BoundedOutput, DiscardOutput, OutputChunk, OutputSink, OutputSinkError,
    OutputStream,
};
pub use ports::CommandRunner;
pub use preflight::{AttemptRequest, ExecutionOptions, PreflightRejection, DEFAULT_SHELL};
pub use step::{LogSummary, OutputLimits, StepOutcome, StepRequest, StepStatus};
