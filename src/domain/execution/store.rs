//! Types of the run state ports (spec 08, "Persistence", "Logs", "Event
//! stream"): the errors, cursors and log slices that
//! [`RunRepository`](super::ports::RunRepository) and
//! [`RunWriter`](super::ports::RunWriter) exchange.

use super::output::OutputStream;
use super::plan::JobKey;
use super::run::{Run, RunEventRecord, RunId};

/// Default and maximum number of events one non-following read returns.
pub const MAX_EVENT_PAGE: usize = 1000;
/// Maximum bytes of one log slice (1 MiB).
pub const MAX_LOG_SLICE_BYTES: u64 = 1024 * 1024;
/// Maximum `tail_lines` of one log slice.
pub const MAX_TAIL_LINES: usize = 1000;
/// Default number of runs kept per workspace.
pub const DEFAULT_RETENTION: usize = 50;
/// Shortest accepted run ID prefix.
pub const MIN_RUN_PREFIX: usize = 8;

/// A run state operation failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RunStoreError {
    /// No run matches the reference.
    #[error("run '{0}' not found")]
    NotFound(String),
    /// More than one run matches a prefix.
    #[error("run reference '{0}' matches more than one run")]
    Ambiguous(String),
    /// Another run of the workspace is active and its owner is alive.
    #[error("workspace busy: run {0} is active")]
    WorkspaceBusy(RunId),
    /// A non-terminal run has no live owner; recover it, then retry.
    #[error("run {0} is not terminal and its owner is gone; it must be recovered first")]
    StaleRun(RunId),
    /// A bad request field.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    /// Reading or writing state failed.
    #[error("{context}: {message}")]
    Io {
        /// What was being done, with the path.
        context: String,
        /// The underlying error.
        message: String,
    },
    /// Stored state could not be parsed.
    #[error("corrupt run state: {0}")]
    Corrupt(String),
}

impl RunStoreError {
    /// An I/O error with context.
    pub fn io(context: impl Into<String>, error: impl std::fmt::Display) -> Self {
        Self::Io {
            context: context.into(),
            message: error.to_string(),
        }
    }

    /// The `ferrous.error/v1` code (spec 08, "Error document").
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "run_not_found",
            Self::Ambiguous(_) => "ambiguous_run_id",
            Self::WorkspaceBusy(_) | Self::StaleRun(_) => "workspace_busy",
            Self::InvalidArgument(_) => "invalid_argument",
            Self::Io { .. } | Self::Corrupt(_) => "state_io",
        }
    }
}

/// A run as stored, with whether its owner still holds the run's lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRun {
    /// The latest snapshot.
    pub run: Run,
    /// Whether an owner process holds the run's lock. A non-terminal run
    /// without one was interrupted and is recovered on the next read.
    pub owner_alive: bool,
}

/// One page of a run's events.
#[derive(Debug, Clone, PartialEq)]
pub struct EventPage {
    /// Events with `seq` greater than the cursor, in order.
    pub events: Vec<RunEventRecord>,
    /// The cursor to resume from (the last returned `seq`, or the request's
    /// cursor when nothing was returned).
    pub next_after: u64,
}

/// Identifies one stored log stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LogKey {
    /// Plan key of the job.
    pub job: JobKey,
    /// 1-based attempt.
    pub attempt: u32,
    /// 0-based step.
    pub step: usize,
    /// Stream.
    pub stream: OutputStream,
}

/// Which part of a stream to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogRange {
    /// `limit` bytes from `offset` (offsets count the stream as the step
    /// wrote it, after redaction).
    Bytes {
        /// First byte.
        offset: u64,
        /// At most [`MAX_LOG_SLICE_BYTES`].
        limit: u64,
    },
    /// The last `lines` lines (at most [`MAX_TAIL_LINES`] and
    /// [`MAX_LOG_SLICE_BYTES`]).
    Tail {
        /// Number of lines.
        lines: usize,
    },
}

/// A log slice request `(run, job, attempt, step, stream)` plus a range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogSliceRequest {
    /// Job name.
    pub job: String,
    /// 1-based attempt.
    pub attempt: u32,
    /// 0-based step.
    pub step: usize,
    /// Stream.
    pub stream: OutputStream,
    /// Range.
    pub range: LogRange,
}

impl LogSliceRequest {
    /// Reject limits above the contract's maximums.
    ///
    /// # Errors
    ///
    /// [`RunStoreError::InvalidArgument`].
    pub fn validate(&self) -> Result<(), RunStoreError> {
        match self.range {
            LogRange::Bytes { limit, .. } if limit > MAX_LOG_SLICE_BYTES => {
                Err(RunStoreError::InvalidArgument(format!(
                    "log slice limit {limit} exceeds {MAX_LOG_SLICE_BYTES} bytes"
                )))
            }
            LogRange::Tail { lines } if lines > MAX_TAIL_LINES => {
                Err(RunStoreError::InvalidArgument(format!(
                    "tail_lines {lines} exceeds {MAX_TAIL_LINES}"
                )))
            }
            _ => Ok(()),
        }
    }
}

/// The reply to a log slice request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogSlice {
    /// The bytes (redacted; not necessarily valid UTF-8).
    pub data: Vec<u8>,
    /// Stream offset of the first returned byte.
    pub offset: u64,
    /// Where the next read continues.
    pub next_offset: u64,
    /// The step has finished and every stored byte up to the end was
    /// returned.
    pub eof: bool,
    /// The request started inside the dropped middle; `next_offset` is the
    /// first retained byte after the gap.
    pub dropped: bool,
    /// Bytes the step wrote to the stream so far.
    pub total_bytes: u64,
    /// For a `tail_lines` read: the 1-based number of the first returned
    /// line within the stored (retained) stream.
    pub first_line: Option<u64>,
}

/// How a client names a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunReference {
    /// The most recently created run of the workspace.
    Latest,
    /// A full run ID.
    Id(RunId),
    /// A unique prefix of at least [`MIN_RUN_PREFIX`] characters.
    Prefix(String),
}

impl RunReference {
    /// Parse `latest`, a full ID or a prefix.
    ///
    /// # Errors
    ///
    /// [`RunStoreError::InvalidArgument`] for a prefix shorter than
    /// [`MIN_RUN_PREFIX`] or with characters a run ID cannot contain.
    pub fn parse(value: &str) -> Result<Self, RunStoreError> {
        if value == "latest" {
            return Ok(Self::Latest);
        }
        if let Some(id) = RunId::parse(value) {
            return Ok(Self::Id(id));
        }
        let prefix = value.to_ascii_lowercase();
        if prefix.len() < MIN_RUN_PREFIX
            || !prefix.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
        {
            return Err(RunStoreError::InvalidArgument(format!(
                "'{value}' is not a run ID, a prefix of at least {MIN_RUN_PREFIX} characters, or 'latest'"
            )));
        }
        Ok(Self::Prefix(prefix))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_parse() {
        assert_eq!(RunReference::parse("latest").unwrap(), RunReference::Latest);
        assert!(matches!(
            RunReference::parse("0f8c1b0e-6c1e-4c4b-9f3a-2a7e0f5d9b11").unwrap(),
            RunReference::Id(_)
        ));
        assert_eq!(
            RunReference::parse("0F8C1B0E").unwrap(),
            RunReference::Prefix("0f8c1b0e".into())
        );
        assert!(RunReference::parse("0f8c").is_err());
        assert!(RunReference::parse("../../etc").is_err());
    }

    #[test]
    fn slice_limits_are_enforced() {
        let request = |range| LogSliceRequest {
            job: "j".into(),
            attempt: 1,
            step: 0,
            stream: OutputStream::Stdout,
            range,
        };
        assert!(request(LogRange::Bytes {
            offset: 0,
            limit: MAX_LOG_SLICE_BYTES
        })
        .validate()
        .is_ok());
        assert!(request(LogRange::Bytes {
            offset: 0,
            limit: MAX_LOG_SLICE_BYTES + 1
        })
        .validate()
        .is_err());
        assert!(request(LogRange::Tail {
            lines: MAX_TAIL_LINES + 1
        })
        .validate()
        .is_err());
    }

    #[test]
    fn error_codes_follow_the_contract() {
        assert_eq!(RunStoreError::io("x", "y").code(), "state_io");
        assert_eq!(RunStoreError::NotFound("x".into()).code(), "run_not_found");
        assert_eq!(
            RunStoreError::Ambiguous("x".into()).code(),
            "ambiguous_run_id"
        );
    }
}
