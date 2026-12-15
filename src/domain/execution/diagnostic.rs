//! Plan diagnostics (spec 08, "Diagnostics", D7).

use super::preflight::PreflightRejection;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Whether a diagnostic prevents the plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// The plan is refused and nothing is spawned.
    Error,
    /// The plan is built; the warning travels with it into the run result.
    Warning,
}

/// The stable, `snake_case` kind of a diagnostic. Clients branch on it, never on
/// the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticKind {
    /// `PipelineConfig::validate` failed.
    IrInvalid,
    /// `version` is not `"1.0"`.
    UnsupportedVersion,
    /// The definition needs a deferred feature (container image, other shell).
    UnsupportedFeature,
    /// A value outside its domain (D4) or one that cannot reach a process.
    InvalidValue,
    /// A `needs` entry names a later job of the same sequential stage (D2).
    NeedsForwardInSequentialStage,
    /// `working_directory` is absolute or leaves the workspace lexically.
    WorkingDirectoryOutsideWorkspace,
    /// The definition sets a `FERROUS_*` variable.
    ReservedEnv,
    /// A granted secret is also set by the definition (#101).
    SecretEnvConflict,
    /// A granted secret is too short to redact (#101).
    SecretTooShort,
    /// A field that is accepted but ignored locally (D5).
    IgnoredField,
    /// `image` ignored because the caller opted in with `ignore_image`.
    ImageIgnored,
    /// A selected job does not exist.
    UnknownJobSelected,
}

impl DiagnosticKind {
    /// The kind as its stable `snake_case` string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::IrInvalid => "ir_invalid",
            Self::UnsupportedVersion => "unsupported_version",
            Self::UnsupportedFeature => "unsupported_feature",
            Self::InvalidValue => "invalid_value",
            Self::NeedsForwardInSequentialStage => "needs_forward_in_sequential_stage",
            Self::WorkingDirectoryOutsideWorkspace => "working_directory_outside_workspace",
            Self::ReservedEnv => "reserved_env",
            Self::SecretEnvConflict => "secret_env_conflict",
            Self::SecretTooShort => "secret_too_short",
            Self::IgnoredField => "ignored_field",
            Self::ImageIgnored => "image_ignored",
            Self::UnknownJobSelected => "unknown_job_selected",
        }
    }

    /// The diagnostic kind of a lexical preflight rejection, or `None` for a
    /// rejection that is not about the definition (platform, workspace).
    pub fn of_rejection(rejection: &PreflightRejection) -> Option<Self> {
        match rejection {
            PreflightRejection::UnsupportedImage { .. }
            | PreflightRejection::ImageOnlyJob { .. }
            | PreflightRejection::UnsupportedShell { .. } => Some(Self::UnsupportedFeature),
            PreflightRejection::WorkingDirectoryOutsideWorkspace { .. } => {
                Some(Self::WorkingDirectoryOutsideWorkspace)
            }
            PreflightRejection::NoCommands { .. }
            | PreflightRejection::InvalidCommand { .. }
            | PreflightRejection::InvalidEnvironment { .. } => Some(Self::InvalidValue),
            PreflightRejection::WorkspaceUnavailable { .. }
            | PreflightRejection::UnsupportedPlatform { .. } => None,
        }
    }
}

impl fmt::Display for DiagnosticKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One validation or planning finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    /// Error or warning.
    pub severity: Severity,
    /// Stable kind.
    pub kind: DiagnosticKind,
    /// Human-readable explanation.
    pub message: String,
    /// JSON Pointer (RFC 6901) into the IR as `pipeline emit --format json`
    /// writes it; `None` when the diagnostic is not about one location.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Stage name, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    /// Job name, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
}

impl Diagnostic {
    /// An error diagnostic.
    pub fn error(kind: DiagnosticKind, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Error,
            kind,
            message: message.into(),
            path: None,
            stage: None,
            job: None,
        }
    }

    /// A warning diagnostic.
    pub fn warning(kind: DiagnosticKind, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Warning,
            ..Self::error(kind, message)
        }
    }

    /// Set the JSON Pointer path.
    #[must_use]
    pub fn at(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    /// Set the stage and job names.
    #[must_use]
    pub fn in_job(mut self, stage: &str, job: Option<&str>) -> Self {
        self.stage = Some(stage.to_string());
        self.job = job.map(str::to_string);
        self
    }

    /// Whether the diagnostic prevents the plan.
    pub fn is_error(&self) -> bool {
        self.severity == Severity::Error
    }
}

/// Escape one JSON Pointer reference token (RFC 6901: `~` → `~0`, `/` → `~1`).
pub fn pointer_token(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

/// Why a plan could not be built: every error diagnostic, plus the warnings
/// found on the way.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the pipeline definition has {} error(s)", self.error_count())]
pub struct PlanRejected {
    /// All diagnostics, errors and warnings, in discovery order.
    pub diagnostics: Vec<Diagnostic>,
}

impl PlanRejected {
    /// Number of error diagnostics.
    pub fn error_count(&self) -> usize {
        self.diagnostics.iter().filter(|d| d.is_error()).count()
    }

    /// The error diagnostics.
    pub fn errors(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics.iter().filter(|d| d.is_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_serialize_as_their_stable_names() {
        for kind in [
            DiagnosticKind::IrInvalid,
            DiagnosticKind::NeedsForwardInSequentialStage,
            DiagnosticKind::WorkingDirectoryOutsideWorkspace,
            DiagnosticKind::ImageIgnored,
            DiagnosticKind::UnknownJobSelected,
        ] {
            assert_eq!(
                serde_json::to_string(&kind).unwrap(),
                format!("\"{}\"", kind.as_str())
            );
        }
    }

    #[test]
    fn rejection_kinds_match_the_preflight_kinds() {
        let rejection = PreflightRejection::WorkingDirectoryOutsideWorkspace {
            job: "j".into(),
            path: "..".into(),
        };
        assert_eq!(
            DiagnosticKind::of_rejection(&rejection).map(DiagnosticKind::as_str),
            Some(rejection.kind())
        );
    }

    #[test]
    fn pointer_tokens_are_escaped() {
        assert_eq!(pointer_token("a/b~c"), "a~1b~0c");
    }

    #[test]
    fn diagnostics_omit_empty_locations() {
        let d = Diagnostic::error(DiagnosticKind::IrInvalid, "bad");
        let json = serde_json::to_value(&d).unwrap();
        assert_eq!(json["severity"], "error");
        assert!(json.get("path").is_none());
    }
}
