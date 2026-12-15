//! Step request and outcome types exchanged with a [`CommandRunner`](super::ports::CommandRunner).

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Per-stream output bounds (spec 08, "Logs").
///
/// The first `head_bytes` and the last `tail_bytes` of each stream are kept;
/// the middle is dropped and recorded as `truncated` / `dropped_bytes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputLimits {
    /// Bytes kept from the start of the stream.
    pub head_bytes: usize,
    /// Bytes kept from the end of the stream.
    pub tail_bytes: usize,
}

impl OutputLimits {
    /// Default head: 1 MiB.
    pub const DEFAULT_HEAD_BYTES: usize = 1024 * 1024;
    /// Default tail: 7 MiB.
    pub const DEFAULT_TAIL_BYTES: usize = 7 * 1024 * 1024;
}

impl Default for OutputLimits {
    fn default() -> Self {
        Self {
            head_bytes: Self::DEFAULT_HEAD_BYTES,
            tail_bytes: Self::DEFAULT_TAIL_BYTES,
        }
    }
}

/// Size and truncation of one output stream of a step, as the result
/// document's `logs.stdout` / `logs.stderr` reports it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogSummary {
    /// Bytes the step wrote to the stream.
    pub bytes: u64,
    /// Whether the middle of the stream was dropped by the limits.
    pub truncated: bool,
    /// How many bytes were dropped.
    pub dropped_bytes: u64,
}

impl LogSummary {
    /// The summary of a stream of `total` bytes stored under `limits`.
    pub fn from_total(total: u64, limits: OutputLimits) -> Self {
        let kept = (limits.head_bytes as u64).saturating_add(limits.tail_bytes as u64);
        let dropped = total.saturating_sub(kept);
        Self {
            bytes: total,
            truncated: dropped > 0,
            dropped_bytes: dropped,
        }
    }
}

/// Everything a runner needs to spawn one step.
///
/// Only [`run_attempt`](super::attempt::run_attempt) builds one, after the
/// preflight checks have passed: the fields are private and there is no public
/// constructor, so no caller can hand a runner a step that skipped preflight.
/// A runner reads it through the getters and does not re-validate it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRequest {
    job: String,
    attempt: u32,
    index: usize,
    command: String,
    working_directory: PathBuf,
    environment: Vec<(String, String)>,
    timeout: Duration,
    output_limits: OutputLimits,
}

/// The parts of a [`StepRequest`], for its crate-private constructor.
pub(super) struct StepRequestParts {
    pub(super) job: String,
    pub(super) attempt: u32,
    pub(super) index: usize,
    pub(super) command: String,
    pub(super) working_directory: PathBuf,
    pub(super) environment: Vec<(String, String)>,
    pub(super) timeout: Duration,
    pub(super) output_limits: OutputLimits,
}

impl StepRequest {
    /// Build a request; only the attempt service calls this, after preflight.
    pub(super) fn new(parts: StepRequestParts) -> Self {
        let StepRequestParts {
            job,
            attempt,
            index,
            command,
            working_directory,
            environment,
            timeout,
            output_limits,
        } = parts;
        Self {
            job,
            attempt,
            index,
            command,
            working_directory,
            environment,
            timeout,
            output_limits,
        }
    }

    /// Name of the job the step belongs to.
    pub fn job(&self) -> &str {
        &self.job
    }

    /// 1-based attempt number.
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    /// 0-based index of the command within the job.
    pub fn index(&self) -> usize {
        self.index
    }

    /// The command string, verbatim; run as `<shell> -c '<command>'`.
    pub fn command(&self) -> &str {
        &self.command
    }

    /// The resolved working directory.
    pub fn working_directory(&self) -> &Path {
        &self.working_directory
    }

    /// Variables set on top of the inherited environment, in precedence
    /// order (later entries win).
    pub fn environment(&self) -> &[(String, String)] {
        &self.environment
    }

    /// Time the step may run before it is terminated as timed out (what is
    /// left of the job's per-attempt timeout).
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Bounds used to compute the step's [`LogSummary`]s.
    pub fn output_limits(&self) -> OutputLimits {
        self.output_limits
    }
}

/// Terminal status of a step (spec 08, "Lifecycle").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    /// Exit code 0.
    Succeeded,
    /// Non-zero exit code, or terminated by a signal (`exit_code: None`,
    /// `signal` set).
    Failed,
    /// The process could not be started; `error` holds the OS error.
    SpawnFailed,
    /// Killed because the job timeout expired.
    TimedOut,
    /// Killed because the run was cancelled.
    Cancelled,
    /// An earlier step in the job did not succeed, or the attempt was
    /// cancelled before the step started.
    NotRun,
}

impl StepStatus {
    /// Whether the step ended in [`StepStatus::Succeeded`].
    pub fn is_success(self) -> bool {
        self == Self::Succeeded
    }
}

/// What happened to one step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepOutcome {
    /// 0-based index of the command within the job.
    pub index: usize,
    /// The command string, verbatim.
    pub command: String,
    /// Terminal status.
    pub status: StepStatus,
    /// The actual exit code, when the process exited normally.
    pub exit_code: Option<i32>,
    /// The signal that terminated the process (Unix), if any.
    pub signal: Option<i32>,
    /// Spawn or runner error (OS error text), if any.
    pub error: Option<String>,
    /// Output could not be read or the sink failed: Ferrous failed around the
    /// step, so the attempt ends with status `error`.
    pub output_error: Option<String>,
    /// When the step started (or was decided, for a step that did not run).
    pub started_at: SystemTime,
    /// Wall-clock duration.
    pub duration: Duration,
    /// Standard output summary.
    pub stdout: LogSummary,
    /// Standard error summary.
    pub stderr: LogSummary,
}

impl StepOutcome {
    /// An outcome for a step that never started a process.
    pub fn not_started(index: usize, command: &str, status: StepStatus) -> Self {
        Self {
            index,
            command: command.to_string(),
            status,
            exit_code: None,
            signal: None,
            error: None,
            output_error: None,
            started_at: SystemTime::now(),
            duration: Duration::ZERO,
            stdout: LogSummary::default(),
            stderr: LogSummary::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_summary_counts_bytes_beyond_the_limits() {
        let limits = OutputLimits {
            head_bytes: 10,
            tail_bytes: 20,
        };
        assert_eq!(
            LogSummary::from_total(30, limits),
            LogSummary {
                bytes: 30,
                truncated: false,
                dropped_bytes: 0
            }
        );
        assert_eq!(
            LogSummary::from_total(45, limits),
            LogSummary {
                bytes: 45,
                truncated: true,
                dropped_bytes: 15
            }
        );
    }

    #[test]
    fn default_limits_follow_the_contract() {
        let limits = OutputLimits::default();
        assert_eq!(limits.head_bytes, 1024 * 1024);
        assert_eq!(limits.tail_bytes, 7 * 1024 * 1024);
    }

    #[test]
    fn step_status_serializes_in_snake_case() {
        assert_eq!(
            serde_json::to_string(&StepStatus::SpawnFailed).unwrap(),
            "\"spawn_failed\""
        );
        assert_eq!(
            serde_json::to_string(&StepStatus::NotRun).unwrap(),
            "\"not_run\""
        );
    }
}
