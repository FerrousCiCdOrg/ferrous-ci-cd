//! Ports of the local execution contract (spec 08, "Layer mapping").
//!
//! Each port is introduced by the leaf that first needs it; this file holds the
//! host runner's port (#98). Signatures use only domain and standard types.

use super::cancel::CancellationToken;
use super::output::OutputSink;
use super::preflight::PreflightRejection;
use super::step::{StepOutcome, StepRequest};
use async_trait::async_trait;
use std::path::{Path, PathBuf};

/// Spawns pipeline steps as processes and reports their outcomes.
///
/// Implemented by infrastructure (for example the host-process runner). The
/// domain service [`run_attempt`](super::attempt::run_attempt) drives it:
/// preflight first, then one [`CommandRunner::run_step`] call per command, in
/// order.
#[async_trait]
pub trait CommandRunner: Send + Sync {
    /// The shell every step runs under (`<shell> -c '<command>'`).
    fn shell(&self) -> &str;

    /// Fail with [`PreflightRejection::UnsupportedPlatform`] when this runner
    /// cannot execute steps on the current platform.
    fn check_platform(&self) -> Result<(), PreflightRejection>;

    /// Resolve a job's working directory against the workspace root without
    /// spawning anything.
    ///
    /// `relative` has already passed the lexical checks. The runner resolves
    /// symbolic links and rejects a directory that resolves outside the root
    /// with [`PreflightRejection::WorkingDirectoryOutsideWorkspace`]. A
    /// directory that does not exist is not rejected here: the first step then
    /// ends `spawn_failed` with the OS error (spec 08, step statuses).
    async fn resolve_working_directory(
        &self,
        workspace_root: &Path,
        relative: Option<&str>,
    ) -> Result<PathBuf, PreflightRejection>;

    /// Run one step to completion, forwarding its output to `output`.
    ///
    /// Never returns an error: a spawn failure, timeout or cancellation is a
    /// [`StepOutcome`] with the matching status. On timeout or cancellation
    /// the step's whole process tree is terminated before this returns.
    async fn run_step(
        &self,
        request: &StepRequest,
        cancel: &CancellationToken,
        output: &dyn OutputSink,
    ) -> StepOutcome;
}

/// Receives every run transition from the coordinator (#99), in order.
///
/// The run state leaf (#100) implements it to persist the run and its event
/// log. Events of concurrently running jobs may be delivered concurrently;
/// implementations use interior mutability and should return quickly. An
/// error ends the run with status `error` (spec 08, "Persistence": disk
/// errors are never swallowed).
#[async_trait]
pub trait ExecutionObserver: Send + Sync {
    /// Record one event.
    async fn on_event(
        &self,
        event: &super::observer::ExecutionEvent,
    ) -> Result<(), super::observer::ObserverError>;
}
