//! Ports of the local execution contract (spec 08, "Layer mapping").
//!
//! Each port is introduced by the leaf that first needs it: the host runner's
//! [`CommandRunner`] (#98), the coordinator's [`ExecutionObserver`] (#99), and
//! the run state ports [`RunRepository`], [`RunWriter`] and
//! [`WorkspaceInspector`] (#100). Signatures use only domain and standard
//! types.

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

/// Stores runs, their ordered events and their step logs (spec 08,
/// "Persistence"; #100).
///
/// Readers never take an owner's lock. Exactly one [`RunWriter`] exists per
/// run at a time: the one [`RunRepository::create`] or
/// [`RunRepository::take_over`] handed out, which holds the run's exclusive
/// owner lock until it is released or its process dies.
#[async_trait]
pub trait RunRepository: Send + Sync {
    /// Allocate `run` (queued) with its first events and return its writer.
    ///
    /// Under a short workspace-level lock (the contract's `RunLock`), the
    /// implementation checks that no other run of the workspace is
    /// non-terminal, takes the new run's owner lock **before** the run is
    /// first persisted, writes it, and prunes old runs beyond its retention.
    ///
    /// # Errors
    ///
    /// [`RunStoreError::WorkspaceBusy`] when an active run's owner is alive;
    /// [`RunStoreError::StaleRun`] when a non-terminal run has no live owner
    /// (recover it through [`RunRepository::take_over`], then retry); I/O
    /// errors with context.
    async fn create(
        &self,
        run: &super::run::Run,
        events: &[super::run::RunEventRecord],
    ) -> Result<Box<dyn RunWriter>, super::store::RunStoreError>;

    /// The latest snapshot of a run.
    ///
    /// # Errors
    ///
    /// [`RunStoreError::NotFound`], or I/O and corruption errors.
    async fn load(
        &self,
        id: super::run::RunId,
    ) -> Result<super::store::StoredRun, super::store::RunStoreError>;

    /// Every stored run, most recently created first.
    ///
    /// # Errors
    ///
    /// I/O errors. Unreadable runs are skipped, not reported.
    async fn list(&self) -> Result<Vec<super::store::StoredRun>, super::store::RunStoreError>;

    /// Resolve a run reference (`latest`, a full ID, or a unique prefix).
    ///
    /// # Errors
    ///
    /// [`RunStoreError::NotFound`], [`RunStoreError::Ambiguous`],
    /// [`RunStoreError::InvalidArgument`].
    async fn resolve(
        &self,
        reference: &str,
    ) -> Result<super::run::RunId, super::store::RunStoreError>;

    /// Take the owner lock of a run whose owner is gone, to recover it. Any
    /// torn last event line is removed first. `None` when an owner holds the
    /// lock.
    ///
    /// # Errors
    ///
    /// [`RunStoreError::NotFound`], or I/O errors.
    async fn take_over(
        &self,
        id: super::run::RunId,
    ) -> Result<Option<Box<dyn RunWriter>>, super::store::RunStoreError>;

    /// Events with `seq > after`, at most `limit` (capped at
    /// [`MAX_EVENT_PAGE`](super::store::MAX_EVENT_PAGE)). A torn last line
    /// is ignored.
    ///
    /// # Errors
    ///
    /// [`RunStoreError::NotFound`], or I/O and corruption errors.
    async fn read_events(
        &self,
        id: super::run::RunId,
        after: u64,
        limit: usize,
    ) -> Result<super::store::EventPage, super::store::RunStoreError>;

    /// A bounded slice of one step's stored stream.
    ///
    /// # Errors
    ///
    /// [`RunStoreError::NotFound`] (run, job, attempt or step),
    /// [`RunStoreError::InvalidArgument`] (limits), or I/O errors.
    async fn read_log(
        &self,
        id: super::run::RunId,
        request: &super::store::LogSliceRequest,
    ) -> Result<super::store::LogSlice, super::store::RunStoreError>;

    /// Record a cancel request for the run's owner to observe.
    ///
    /// # Errors
    ///
    /// [`RunStoreError::NotFound`], or I/O errors.
    async fn request_cancel(
        &self,
        id: super::run::RunId,
    ) -> Result<(), super::store::RunStoreError>;
}

/// The owner's handle on one run: the only writer of its snapshot, events
/// and logs. Holding it means holding the run's owner lock.
#[async_trait]
pub trait RunWriter: Send + Sync {
    /// The run.
    fn run_id(&self) -> super::run::RunId;

    /// The `seq` of the last event persisted (0 when none).
    fn last_seq(&self) -> u64;

    /// Append events (their `seq` must continue from [`RunWriter::last_seq`]
    /// without gaps). On failure nothing of the batch remains visible.
    ///
    /// # Errors
    ///
    /// I/O errors with context, or a `seq` gap.
    async fn append_events(
        &self,
        events: &[super::run::RunEventRecord],
    ) -> Result<(), super::store::RunStoreError>;

    /// Atomically replace the run's snapshot.
    ///
    /// # Errors
    ///
    /// I/O errors with context.
    async fn save(&self, run: &super::run::Run) -> Result<(), super::store::RunStoreError>;

    /// Append (already redacted) output to one step stream, keeping only the
    /// head and tail allowed by the run's log limits.
    ///
    /// # Errors
    ///
    /// I/O errors with context.
    async fn write_log(
        &self,
        key: super::store::LogKey,
        data: &[u8],
    ) -> Result<(), super::store::RunStoreError>;

    /// Whether a client recorded a cancel request.
    ///
    /// # Errors
    ///
    /// I/O errors with context.
    async fn cancel_requested(&self) -> Result<bool, super::store::RunStoreError>;

    /// Flush everything and release the owner lock. Further writes fail.
    ///
    /// # Errors
    ///
    /// I/O errors with context.
    async fn release(&self) -> Result<(), super::store::RunStoreError>;
}

/// A workspace could not be inspected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("cannot inspect workspace: {0}")]
pub struct WorkspaceInspectionError(pub String);

/// Computes source identity (spec 08, "Source identity"): Git-aware, with a
/// filesystem fallback.
#[async_trait]
pub trait WorkspaceInspector: Send + Sync {
    /// The source identity of the workspace at `root`, with the start digest.
    ///
    /// # Errors
    ///
    /// The workspace cannot be read.
    async fn identity(
        &self,
        root: &Path,
    ) -> Result<super::identity::SourceIdentity, WorkspaceInspectionError>;

    /// The current source digest of the workspace at `root`.
    ///
    /// # Errors
    ///
    /// The workspace cannot be read.
    async fn digest(&self, root: &Path) -> Result<String, WorkspaceInspectionError>;
}
