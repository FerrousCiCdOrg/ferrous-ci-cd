//! Versioned documents of local runs that are not the run itself (spec 08,
//! "Error document", "Client contract").
//!
//! The result (`ferrous.run-result/v1`) and event (`ferrous.run-event/v1`)
//! documents are the serialized domain [`Run`] and [`RunEventRecord`]; this
//! module adds the error document and the replies of the inspect commands,
//! which every client (CLI, MCP, TUI) renders the same way.

use crate::domain::execution::store::EventPage;
use crate::domain::execution::{
    Diagnostic, DiagnosticKind, LogSlice, OutputStream, PlanRejected, Run, RunEventRecord, RunId,
    RunState,
};
use serde::Serialize;
use std::fmt;

/// Schema of [`ErrorDocument`].
pub const ERROR_SCHEMA: &str = "ferrous.error/v1";
/// Schema of [`RunListDocument`].
pub const RUN_LIST_SCHEMA: &str = "ferrous.run-list/v1";
/// Schema of [`EventPageDocument`].
pub const EVENT_PAGE_SCHEMA: &str = "ferrous.event-page/v1";
/// Schema of [`LogSliceDocument`].
pub const LOG_SLICE_SCHEMA: &str = "ferrous.log-slice/v1";
/// Schema of [`CancelDocument`].
pub const CANCEL_SCHEMA: &str = "ferrous.cancel/v1";
/// Schema of [`ValidationDocument`].
pub const VALIDATION_SCHEMA: &str = "ferrous.validation/v1";

/// The first-release `ferrous.error/v1` codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// A bad request field or option.
    InvalidArgument,
    /// The definition does not parse, validate or plan.
    InvalidDefinition,
    /// No definition file was found.
    DefinitionNotFound,
    /// MCP: the definition has no trust record (#101).
    UntrustedDefinition,
    /// `deploy` without an authorization record (#101).
    UnauthorizedSideEffect,
    /// Another run of the workspace is active.
    WorkspaceBusy,
    /// No run matches the reference.
    RunNotFound,
    /// A prefix matches more than one run.
    AmbiguousRunId,
    /// Host execution is not supported here (Windows is deferred).
    UnsupportedPlatform,
    /// Reading or writing state, or reading the workspace, failed.
    StateIo,
    /// Anything else.
    Internal,
}

impl ErrorCode {
    /// The stable `snake_case` code.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArgument => "invalid_argument",
            Self::InvalidDefinition => "invalid_definition",
            Self::DefinitionNotFound => "definition_not_found",
            Self::UntrustedDefinition => "untrusted_definition",
            Self::UnauthorizedSideEffect => "unauthorized_side_effect",
            Self::WorkspaceBusy => "workspace_busy",
            Self::RunNotFound => "run_not_found",
            Self::AmbiguousRunId => "ambiguous_run_id",
            Self::UnsupportedPlatform => "unsupported_platform",
            Self::StateIo => "state_io",
            Self::Internal => "internal",
        }
    }

    /// Parse a code; unknown codes are [`ErrorCode::Internal`].
    pub fn parse(code: &str) -> Self {
        match code {
            "invalid_argument" => Self::InvalidArgument,
            "invalid_definition" => Self::InvalidDefinition,
            "definition_not_found" => Self::DefinitionNotFound,
            "untrusted_definition" => Self::UntrustedDefinition,
            "unauthorized_side_effect" => Self::UnauthorizedSideEffect,
            "workspace_busy" => Self::WorkspaceBusy,
            "run_not_found" => Self::RunNotFound,
            "ambiguous_run_id" => Self::AmbiguousRunId,
            "unsupported_platform" => Self::UnsupportedPlatform,
            "state_io" => Self::StateIo,
            _ => Self::Internal,
        }
    }

    /// Whether the same request may succeed later unchanged: only a busy
    /// workspace frees itself.
    pub fn retryable(self) -> bool {
        self == Self::WorkspaceBusy
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A failed local request: what every client reports as `ferrous.error/v1`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct LocalError {
    /// The code clients branch on.
    pub code: ErrorCode,
    /// Human-readable explanation.
    pub message: String,
    /// The run concerned, when there is one.
    pub run_id: Option<RunId>,
    /// Definition diagnostics, for `invalid_definition` and
    /// `invalid_argument` (`unknown_job_selected`).
    pub diagnostics: Vec<Diagnostic>,
}

impl LocalError {
    /// An error without run or diagnostics.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            run_id: None,
            diagnostics: Vec::new(),
        }
    }

    /// Attach diagnostics.
    #[must_use]
    pub fn with_diagnostics(mut self, diagnostics: Vec<Diagnostic>) -> Self {
        self.diagnostics = diagnostics;
        self
    }

    /// The `ferrous.error/v1` document.
    pub fn document(&self) -> ErrorDocument {
        ErrorDocument {
            schema: ERROR_SCHEMA,
            code: self.code,
            message: self.message.clone(),
            run_id: self.run_id,
            diagnostics: self.diagnostics.clone(),
            retryable: self.code.retryable(),
        }
    }
}

impl From<PlanRejected> for LocalError {
    /// A plan whose only errors are unknown `--job` names is a bad request
    /// (`invalid_argument`); any other error is `invalid_definition`.
    fn from(rejected: PlanRejected) -> Self {
        let code = if rejected
            .errors()
            .all(|d| d.kind == DiagnosticKind::UnknownJobSelected)
        {
            ErrorCode::InvalidArgument
        } else {
            ErrorCode::InvalidDefinition
        };
        Self::new(code, rejected.to_string()).with_diagnostics(rejected.diagnostics)
    }
}

/// `ferrous.error/v1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorDocument {
    /// Always [`ERROR_SCHEMA`].
    pub schema: &'static str,
    /// The code.
    pub code: ErrorCode,
    /// Explanation.
    pub message: String,
    /// The run concerned.
    pub run_id: Option<RunId>,
    /// Diagnostics.
    pub diagnostics: Vec<Diagnostic>,
    /// Whether retrying unchanged may succeed.
    pub retryable: bool,
}

/// One run of `ferrous.run-list/v1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunSummary {
    /// The run.
    pub run_id: RunId,
    /// The rerun's parent.
    pub parent_run_id: Option<RunId>,
    /// Status.
    pub status: RunState,
    /// Whether jobs were left out by selection.
    pub partial: bool,
    /// RFC 3339 creation time.
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// Duration, once finished.
    pub duration_ms: Option<u64>,
    /// The definition, relative to the workspace root.
    pub definition: String,
    /// The run-time verdict, once finished.
    pub commit_ready: Option<bool>,
}

impl From<&Run> for RunSummary {
    fn from(run: &Run) -> Self {
        Self {
            run_id: run.run_id(),
            parent_run_id: run.parent_run_id(),
            status: run.status(),
            partial: run.is_partial(),
            created_at: run.created_at(),
            duration_ms: run
                .finished_at()
                .zip(run.started_at().or(Some(run.created_at())))
                .and_then(|(end, start)| u64::try_from((end - start).num_milliseconds()).ok()),
            definition: run.definition().path.clone(),
            commit_ready: run.verdict().map(|v| v.commit_ready),
        }
    }
}

/// `ferrous.run-list/v1`: the runs of a workspace, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunListDocument {
    /// Always [`RUN_LIST_SCHEMA`].
    pub schema: &'static str,
    /// The runs.
    pub runs: Vec<RunSummary>,
}

impl RunListDocument {
    /// The list of `runs`.
    pub fn new(runs: &[Run]) -> Self {
        Self {
            schema: RUN_LIST_SCHEMA,
            runs: runs.iter().map(RunSummary::from).collect(),
        }
    }
}

/// `ferrous.event-page/v1`: one non-following page of events.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EventPageDocument {
    /// Always [`EVENT_PAGE_SCHEMA`].
    pub schema: &'static str,
    /// The run.
    pub run_id: RunId,
    /// `ferrous.run-event/v1` events after the cursor.
    pub events: Vec<RunEventRecord>,
    /// The cursor to resume from (`--after`).
    pub next_after: u64,
}

impl EventPageDocument {
    /// The document of `page`.
    pub fn new(run_id: RunId, page: EventPage) -> Self {
        Self {
            schema: EVENT_PAGE_SCHEMA,
            run_id,
            events: page.events,
            next_after: page.next_after,
        }
    }
}

/// `ferrous.log-slice/v1`: one slice of a step's stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LogSliceDocument {
    /// Always [`LOG_SLICE_SCHEMA`].
    pub schema: &'static str,
    /// The run.
    pub run_id: RunId,
    /// Job name.
    pub job: String,
    /// 1-based attempt.
    pub attempt: u32,
    /// 0-based step.
    pub step: usize,
    /// Stream.
    pub stream: OutputStream,
    /// The bytes as (lossy) UTF-8, redacted.
    pub data: String,
    /// Stream offset of the first returned byte.
    pub offset: u64,
    /// Where the next read continues.
    pub next_offset: u64,
    /// The step finished and everything stored was returned.
    pub eof: bool,
    /// The request started inside the dropped middle of the stream.
    pub dropped: bool,
    /// Bytes the step wrote so far.
    pub total_bytes: u64,
    /// For a tail read, the 1-based number of the first returned line.
    pub first_line: Option<u64>,
}

impl LogSliceDocument {
    /// The document of `slice`.
    pub fn new(
        run_id: RunId,
        job: &str,
        attempt: u32,
        step: usize,
        stream: OutputStream,
        slice: &LogSlice,
    ) -> Self {
        Self {
            schema: LOG_SLICE_SCHEMA,
            run_id,
            job: job.to_string(),
            attempt,
            step,
            stream,
            data: String::from_utf8_lossy(&slice.data).into_owned(),
            offset: slice.offset,
            next_offset: slice.next_offset,
            eof: slice.eof,
            dropped: slice.dropped,
            total_bytes: slice.total_bytes,
            first_line: slice.first_line,
        }
    }
}

/// `ferrous.cancel/v1`: the reply to a cancel request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CancelDocument {
    /// Always [`CANCEL_SCHEMA`].
    pub schema: &'static str,
    /// The run.
    pub run_id: RunId,
    /// Its status when the request was handled; terminal means nothing was
    /// requested.
    pub status: RunState,
    /// Whether a request was recorded for the owner.
    pub requested: bool,
}

/// What a valid definition holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DefinitionSummary {
    /// IR version.
    pub version: String,
    /// Number of stages.
    pub stages: usize,
    /// Number of jobs.
    pub jobs: usize,
    /// Number of triggers.
    pub triggers: usize,
}

/// `ferrous.validation/v1`: `pipeline validate --format json` on a valid
/// definition (an invalid one is a `ferrous.error/v1` document).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidationDocument {
    /// Always [`VALIDATION_SCHEMA`].
    pub schema: &'static str,
    /// Always `true`; an invalid definition is an error document.
    pub valid: bool,
    /// The file as given.
    pub path: String,
    /// `sha256:` of the file's bytes.
    pub file_digest: String,
    /// `sha256:` of the canonical JSON IR.
    pub ir_digest: String,
    /// Counts.
    pub summary: DefinitionSummary,
    /// Warnings (none from the IR validation today).
    pub diagnostics: Vec<Diagnostic>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_round_trip_and_only_busy_is_retryable() {
        for code in [
            ErrorCode::InvalidArgument,
            ErrorCode::InvalidDefinition,
            ErrorCode::DefinitionNotFound,
            ErrorCode::UntrustedDefinition,
            ErrorCode::UnauthorizedSideEffect,
            ErrorCode::WorkspaceBusy,
            ErrorCode::RunNotFound,
            ErrorCode::AmbiguousRunId,
            ErrorCode::UnsupportedPlatform,
            ErrorCode::StateIo,
            ErrorCode::Internal,
        ] {
            assert_eq!(ErrorCode::parse(code.as_str()), code);
            assert_eq!(
                serde_json::to_value(code).unwrap(),
                serde_json::Value::String(code.as_str().into())
            );
            assert_eq!(code.retryable(), code == ErrorCode::WorkspaceBusy);
        }
    }

    #[test]
    fn unknown_selected_jobs_are_a_bad_argument_other_errors_a_bad_definition() {
        let unknown = Diagnostic::error(DiagnosticKind::UnknownJobSelected, "no job 'x'");
        let warning = Diagnostic::warning(DiagnosticKind::IgnoredField, "cache");
        let error: LocalError = PlanRejected {
            diagnostics: vec![unknown.clone(), warning],
        }
        .into();
        assert_eq!(error.code, ErrorCode::InvalidArgument);
        assert_eq!(error.diagnostics.len(), 2);

        let error: LocalError = PlanRejected {
            diagnostics: vec![
                unknown,
                Diagnostic::error(DiagnosticKind::UnsupportedFeature, "image"),
            ],
        }
        .into();
        assert_eq!(error.code, ErrorCode::InvalidDefinition);
    }

    #[test]
    fn the_error_document_follows_the_contract() {
        let doc =
            serde_json::to_value(LocalError::new(ErrorCode::WorkspaceBusy, "busy").document())
                .unwrap();
        assert_eq!(doc["schema"], ERROR_SCHEMA);
        assert_eq!(doc["code"], "workspace_busy");
        assert_eq!(doc["retryable"], true);
        assert!(doc["run_id"].is_null());
        assert_eq!(doc["diagnostics"], serde_json::json!([]));
    }
}
