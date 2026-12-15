//! [`HostProcessRunner`]: the Tokio host-process implementation of
//! [`CommandRunner`].
//!
//! Each step runs as `/bin/sh -c '<command>'` with stdin from `/dev/null`, in
//! its own process group (Unix). On timeout or cancellation the whole group
//! receives `SIGTERM`, then `SIGKILL` after the grace period; once the shell
//! has exited, whatever is left in its group is killed so the step's pipes
//! close. Both pipes are drained concurrently in fixed-size chunks, so a chatty
//! child never stalls on a full pipe and memory does not grow with output size.
//!
//! Host execution is not a sandbox. Windows is deferred (spec 08, D11): there
//! the runner reports `unsupported_platform` and spawns nothing.

use crate::domain::execution::{
    CancellationToken, CommandRunner, OutputSink, PreflightRejection, StepOutcome, StepRequest,
    DEFAULT_SHELL,
};
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Default time between `SIGTERM` and `SIGKILL` (spec 08: 10 seconds).
pub const DEFAULT_KILL_GRACE: Duration = Duration::from_secs(10);

/// Default time to keep reading output after the step's process group is
/// gone, for pipes held open by a process that left the group.
///
/// It is an idle timeout: while output is still being read or stored, the
/// runner keeps waiting, up to [`DRAIN_PROGRESS_LIMIT`] times this value.
pub const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// How many drain timeouts the runner waits in total while the drain keeps
/// making progress (a slow sink flushing the last buffered output), before it
/// gives up on a process that left the group and keeps writing.
pub const DRAIN_PROGRESS_LIMIT: u32 = 10;

/// Runs steps as child processes of the current user.
#[derive(Debug, Clone)]
pub struct HostProcessRunner {
    shell: String,
    // Only the Unix process supervisor reads these; Windows is deferred.
    #[cfg_attr(not(unix), allow(dead_code))]
    kill_grace: Duration,
    #[cfg_attr(not(unix), allow(dead_code))]
    drain_timeout: Duration,
}

impl Default for HostProcessRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl HostProcessRunner {
    /// A runner using `/bin/sh` and the default grace period.
    pub fn new() -> Self {
        Self {
            shell: DEFAULT_SHELL.to_string(),
            kill_grace: DEFAULT_KILL_GRACE,
            drain_timeout: DEFAULT_DRAIN_TIMEOUT,
        }
    }

    /// Use another shell binary (tests use a missing path to provoke a spawn
    /// failure). Jobs are still rejected unless they request this shell or
    /// none.
    #[must_use]
    pub fn with_shell(mut self, shell: impl Into<String>) -> Self {
        self.shell = shell.into();
        self
    }

    /// Set the time between `SIGTERM` and `SIGKILL`.
    #[must_use]
    pub fn with_kill_grace(mut self, grace: Duration) -> Self {
        self.kill_grace = grace;
        self
    }

    /// Set how long to keep draining output after the process group is gone.
    #[must_use]
    pub fn with_drain_timeout(mut self, timeout: Duration) -> Self {
        self.drain_timeout = timeout;
        self
    }
}

#[async_trait]
impl CommandRunner for HostProcessRunner {
    fn shell(&self) -> &str {
        &self.shell
    }

    fn check_platform(&self) -> Result<(), PreflightRejection> {
        if cfg!(unix) {
            Ok(())
        } else {
            Err(PreflightRejection::UnsupportedPlatform {
                platform: std::env::consts::OS.to_string(),
            })
        }
    }

    async fn resolve_working_directory(
        &self,
        workspace_root: &Path,
        relative: Option<&str>,
    ) -> Result<PathBuf, PreflightRejection> {
        let root = tokio::fs::canonicalize(workspace_root).await.map_err(|e| {
            PreflightRejection::WorkspaceUnavailable {
                path: workspace_root.display().to_string(),
                reason: e.to_string(),
            }
        })?;
        let Some(relative) = relative else {
            return Ok(root);
        };
        let joined = root.join(relative);
        match tokio::fs::canonicalize(&joined).await {
            Ok(resolved) if resolved.starts_with(&root) => Ok(resolved),
            Ok(_) => Err(PreflightRejection::WorkingDirectoryOutsideWorkspace {
                job: String::new(),
                path: relative.to_string(),
            }),
            // Missing (or unreadable) directories surface as a spawn failure
            // of the first step, with the OS error.
            Err(_) => Ok(joined),
        }
    }

    async fn run_step(
        &self,
        request: &StepRequest,
        cancel: &CancellationToken,
        output: &dyn OutputSink,
    ) -> StepOutcome {
        #[cfg(unix)]
        {
            unix::run_step(self, request, cancel, output).await
        }
        #[cfg(not(unix))]
        {
            let _ = (cancel, output);
            let mut outcome = StepOutcome::not_started(
                request.index(),
                request.command(),
                crate::domain::execution::StepStatus::SpawnFailed,
            );
            outcome.error = Some(format!(
                "host execution is not supported on {}",
                std::env::consts::OS
            ));
            outcome
        }
    }
}

#[cfg(unix)]
mod unix {
    use super::{HostProcessRunner, DRAIN_PROGRESS_LIMIT};
    use crate::domain::execution::{
        CancelLevel, CancellationToken, LogSummary, OutputChunk, OutputSink, OutputStream,
        StepOutcome, StepRequest, StepStart, StepStatus,
    };
    use std::os::unix::process::ExitStatusExt;
    use std::pin::pin;
    use std::process::{ExitStatus, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;
    use std::time::{Instant, SystemTime};
    use tokio::io::{AsyncRead, AsyncReadExt};
    use tokio::process::{Child, Command};

    /// Read size per chunk; also the per-stream read buffer.
    const CHUNK_SIZE: usize = 8 * 1024;

    /// Why the step's process stopped.
    enum Ending {
        Exited(std::io::Result<ExitStatus>),
        TimedOut(std::io::Result<ExitStatus>),
        Cancelled(std::io::Result<ExitStatus>),
    }

    /// Kills the step's process group with `SIGKILL` when dropped, so a
    /// dropped `run_step` future never leaves the tree running.
    struct GroupGuard {
        pgid: libc::pid_t,
    }

    impl GroupGuard {
        fn signal(&self, signal: libc::c_int) {
            // SAFETY: `kill` has no memory-safety preconditions. A negative
            // pid addresses the process group `pgid`, which this runner
            // created for the step (`process_group(0)`), so the signal only
            // reaches that step's processes. Errors (`ESRCH`: the group is
            // already empty) are expected and ignored.
            unsafe {
                libc::kill(-self.pgid, signal);
            }
        }
    }

    impl Drop for GroupGuard {
        fn drop(&mut self) {
            self.signal(libc::SIGKILL);
        }
    }

    #[derive(Default)]
    struct StreamState {
        bytes: AtomicU64,
        /// Incremented after every read and every sink write, so that the
        /// drain timeout can tell a slow sink from a pipe nobody closes.
        progress: AtomicU64,
        error: Mutex<Option<String>>,
    }

    impl StreamState {
        fn record_error(&self, message: String) {
            let mut slot = self
                .error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slot.get_or_insert(message);
        }

        fn has_error(&self) -> bool {
            self.error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
        }

        fn take_error(&self) -> Option<String> {
            self.error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
        }
    }

    pub(super) async fn run_step(
        runner: &HostProcessRunner,
        request: &StepRequest,
        cancel: &CancellationToken,
        output: &dyn OutputSink,
    ) -> StepOutcome {
        let started_at = SystemTime::now();
        let start = Instant::now();

        let mut command = Command::new(&runner.shell);
        command
            .arg("-c")
            .arg(request.command())
            .current_dir(request.working_directory())
            .envs(request.environment().iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => {
                let mut outcome = StepOutcome::not_started(
                    request.index(),
                    request.command(),
                    StepStatus::SpawnFailed,
                );
                outcome.started_at = started_at;
                outcome.duration = start.elapsed();
                outcome.error = Some(format!(
                    "cannot spawn '{} -c' in '{}': {e}",
                    runner.shell,
                    request.working_directory().display()
                ));
                return outcome;
            }
        };
        let Some(pid) = child.id().and_then(|id| libc::pid_t::try_from(id).ok()) else {
            // `id()` is only `None` after the child was polled to completion.
            let mut outcome = StepOutcome::not_started(
                request.index(),
                request.command(),
                StepStatus::SpawnFailed,
            );
            outcome.error = Some("spawned process has no pid".into());
            return outcome;
        };
        let guard = GroupGuard { pgid: pid };

        let stdout_state = StreamState::default();
        let stderr_state = StreamState::default();
        report_start(request, pid, output, &stdout_state).await;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let mut drains = pin!(async {
            tokio::join!(
                drain(stdout, request, OutputStream::Stdout, output, &stdout_state),
                drain(stderr, request, OutputStream::Stderr, output, &stderr_state),
            );
        });
        let mut drained = false;
        let ending = {
            let mut supervise = pin!(supervise(runner, request, cancel, &mut child, &guard));
            loop {
                tokio::select! {
                    ending = &mut supervise => break ending,
                    () = &mut drains, if !drained => drained = true,
                }
            }
        };
        // The shell is gone: dropping the guard SIGKILLs whatever is left in
        // its group so the pipes close, then reading finishes. The group id
        // cannot name another group while any member is alive; if none is
        // left the signal fails with ESRCH. (A new process would have to reuse
        // the reaped leader's pid in between, which needs a full pid wrap.)
        drop(guard);
        if !drained {
            let progress = || {
                stdout_state.progress.load(Ordering::Relaxed)
                    + stderr_state.progress.load(Ordering::Relaxed)
            };
            let mut idle_windows_left = DRAIN_PROGRESS_LIMIT;
            loop {
                let before = progress();
                if tokio::time::timeout(runner.drain_timeout, &mut drains)
                    .await
                    .is_ok()
                {
                    break;
                }
                idle_windows_left -= 1;
                if progress() == before || idle_windows_left == 0 {
                    stdout_state.record_error(format!(
                        "output not finished {:?} after the step's process group ended (a process that left the group holds the pipes open, or the output sink is stalled); stopped reading",
                        runner.drain_timeout * (DRAIN_PROGRESS_LIMIT - idle_windows_left)
                    ));
                    break;
                }
            }
        }

        let mut outcome = outcome_from(request, ending, &stdout_state, &stderr_state);
        outcome.started_at = started_at;
        outcome.duration = start.elapsed();
        outcome
    }

    /// Tell the sink the step's process exists. The group ID equals the
    /// leader's pid (`process_group(0)`); run state records it for
    /// `possibly_orphaned`. A sink that cannot record the start fails the
    /// step's output like a failed write.
    async fn report_start(
        request: &StepRequest,
        pid: libc::pid_t,
        output: &dyn OutputSink,
        state: &StreamState,
    ) {
        let start = StepStart {
            job: request.job(),
            attempt: request.attempt(),
            step: request.index(),
            process_group: u32::try_from(pid).ok(),
        };
        if let Err(error) = output.step_started(start).await {
            state.record_error(error.to_string());
        }
    }

    /// Turn the process ending and the stream counters into a step outcome.
    fn outcome_from(
        request: &StepRequest,
        ending: Ending,
        stdout_state: &StreamState,
        stderr_state: &StreamState,
    ) -> StepOutcome {
        let (status, wait) = match ending {
            Ending::Exited(wait) => (None, wait),
            Ending::TimedOut(wait) => (Some(StepStatus::TimedOut), wait),
            Ending::Cancelled(wait) => (Some(StepStatus::Cancelled), wait),
        };
        let mut outcome =
            StepOutcome::not_started(request.index(), request.command(), StepStatus::Failed);
        match wait {
            Ok(exit) => {
                outcome.exit_code = exit.code();
                outcome.signal = exit.signal();
                outcome.status = status.unwrap_or(if exit.success() {
                    StepStatus::Succeeded
                } else {
                    StepStatus::Failed
                });
            }
            Err(e) => {
                outcome.status = status.unwrap_or(StepStatus::Failed);
                outcome.error = Some(format!("waiting for the step's process failed: {e}"));
            }
        }
        outcome.output_error = stdout_state
            .take_error()
            .or_else(|| stderr_state.take_error());
        outcome.stdout = LogSummary::from_total(
            stdout_state.bytes.load(Ordering::Relaxed),
            request.output_limits(),
        );
        outcome.stderr = LogSummary::from_total(
            stderr_state.bytes.load(Ordering::Relaxed),
            request.output_limits(),
        );
        outcome
    }

    /// Wait for the shell to exit, the timeout, or a cancellation; terminate
    /// the group in the latter two cases.
    async fn supervise(
        runner: &HostProcessRunner,
        request: &StepRequest,
        cancel: &CancellationToken,
        child: &mut Child,
        guard: &GroupGuard,
    ) -> Ending {
        enum Trigger {
            Exit(std::io::Result<ExitStatus>),
            Timeout,
            Cancel,
        }
        let trigger = tokio::select! {
            biased;
            () = cancel.cancelled() => Trigger::Cancel,
            wait = child.wait() => Trigger::Exit(wait),
            () = tokio::time::sleep(request.timeout()) => Trigger::Timeout,
        };
        match trigger {
            Trigger::Exit(wait) => Ending::Exited(wait),
            Trigger::Timeout => Ending::TimedOut(terminate(runner, cancel, child, guard).await),
            Trigger::Cancel => Ending::Cancelled(terminate(runner, cancel, child, guard).await),
        }
    }

    /// `SIGTERM` the group, then `SIGKILL` after the grace period or at once
    /// on an immediate cancellation.
    async fn terminate(
        runner: &HostProcessRunner,
        cancel: &CancellationToken,
        child: &mut Child,
        guard: &GroupGuard,
    ) -> std::io::Result<ExitStatus> {
        if cancel.level() == CancelLevel::Immediate {
            guard.signal(libc::SIGKILL);
            return child.wait().await;
        }
        guard.signal(libc::SIGTERM);
        tokio::select! {
            wait = child.wait() => return wait,
            () = tokio::time::sleep(runner.kill_grace) => {}
            () = cancel.escalated() => {}
        }
        guard.signal(libc::SIGKILL);
        child.wait().await
    }

    /// Read one pipe to EOF in fixed-size chunks, counting bytes and
    /// forwarding chunks to the sink until it fails.
    async fn drain<R: AsyncRead + Unpin>(
        reader: Option<R>,
        request: &StepRequest,
        stream: OutputStream,
        sink: &dyn OutputSink,
        state: &StreamState,
    ) {
        let Some(mut reader) = reader else {
            return;
        };
        let mut buffer = vec![0u8; CHUNK_SIZE];
        loop {
            match reader.read(&mut buffer).await {
                Ok(0) => return,
                Ok(n) => {
                    state.bytes.fetch_add(n as u64, Ordering::Relaxed);
                    state.progress.fetch_add(1, Ordering::Relaxed);
                    if !state.has_error() {
                        let chunk = OutputChunk {
                            job: request.job(),
                            attempt: request.attempt(),
                            step: request.index(),
                            stream,
                            data: &buffer[..n],
                        };
                        if let Err(e) = sink.write(chunk).await {
                            state.record_error(format!("{stream:?}: {e}"));
                        }
                        state.progress.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    state.record_error(format!("reading {stream:?} failed: {e}"));
                    return;
                }
            }
        }
    }
}
