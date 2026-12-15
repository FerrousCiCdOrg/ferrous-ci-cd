//! Checks that reject a job attempt before any process is spawned.
//!
//! These are configuration checks, not confinement: host execution is not a
//! sandbox (spec 08, "Host execution is not a sandbox"). The plan builder
//! (#99) runs the same lexical rules over the whole definition, through the
//! per-rule functions below, and reports every violation as a diagnostic; the
//! attempt service repeats them so that no caller can reach a spawn without
//! them.

use serde::Serialize;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

/// The only shell of the first release (spec 08, "Shells and supported
/// platforms").
pub const DEFAULT_SHELL: &str = "/bin/sh";

/// Caller opt-ins that change what preflight accepts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ExecutionOptions {
    /// Run jobs that declare an `image` on the host anyway (the `--ignore-image`
    /// opt-in). The caller records the ignored image in the parity record.
    pub ignore_image: bool,
}

/// One attempt of one job, as the scheduler hands it to the runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptRequest {
    /// Job name.
    pub job: String,
    /// 1-based attempt number.
    pub attempt: u32,
    /// Canonical absolute path of the workspace root.
    pub workspace_root: PathBuf,
    /// `job.working_directory`, relative to the workspace root.
    pub working_directory: Option<String>,
    /// `job.image`; rejected unless [`ExecutionOptions::ignore_image`].
    pub image: Option<String>,
    /// A requested shell. `None` means [`DEFAULT_SHELL`]; any other shell than
    /// the runner's is rejected (the IR has no `shell` field yet).
    pub shell: Option<String>,
    /// The job's commands; one step each, run in order.
    pub commands: Vec<String>,
    /// Resolved environment, in precedence order (later entries win).
    pub environment: Vec<(String, String)>,
    /// The job's per-attempt timeout, shared by all of its steps.
    pub timeout: Duration,
    /// Output bounds per stream.
    pub output_limits: super::step::OutputLimits,
}

/// Why an attempt was refused before anything was spawned.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PreflightRejection {
    /// The job declares a container image and the caller did not opt in.
    #[error("job '{job}' requires container image '{image}'; container execution is not supported (opt in with ignore_image to run on the host)")]
    UnsupportedImage {
        /// Job name.
        job: String,
        /// The declared image.
        image: String,
    },
    /// The job has an image but no commands: there is nothing to run on the
    /// host, even with `ignore_image`.
    #[error("job '{job}' has no commands; image-only jobs cannot run on the host")]
    ImageOnlyJob {
        /// Job name.
        job: String,
    },
    /// The job has no commands at all.
    #[error("job '{job}' has no commands")]
    NoCommands {
        /// Job name.
        job: String,
    },
    /// The job requests a shell this runner does not provide.
    #[error("job '{job}' requests shell '{requested}'; only '{supported}' is supported")]
    UnsupportedShell {
        /// Job name.
        job: String,
        /// The requested shell.
        requested: String,
        /// The runner's shell.
        supported: String,
    },
    /// The working directory is absolute, leaves the root lexically, or
    /// resolves outside the root through a symbolic link.
    #[error("job '{job}': working directory '{path}' is outside the workspace")]
    WorkingDirectoryOutsideWorkspace {
        /// Job name.
        job: String,
        /// The working directory as declared.
        path: String,
    },
    /// The workspace root could not be resolved.
    #[error("workspace root '{path}' cannot be resolved: {reason}")]
    WorkspaceUnavailable {
        /// The workspace root.
        path: String,
        /// The OS error.
        reason: String,
    },
    /// A command contains a NUL byte and cannot be passed to a process.
    #[error("job '{job}': command {index} contains a NUL byte")]
    InvalidCommand {
        /// Job name.
        job: String,
        /// 0-based command index.
        index: usize,
    },
    /// An environment entry cannot be passed to a process: its name is
    /// empty or contains `=` or a NUL byte, or its value contains a NUL byte.
    #[error("job '{job}': environment variable '{name}' has an invalid name or value")]
    InvalidEnvironment {
        /// Job name.
        job: String,
        /// The variable name (with any NUL byte escaped).
        name: String,
    },
    /// Host execution is not supported on this platform (Windows is deferred).
    #[error("host execution is not supported on {platform}")]
    UnsupportedPlatform {
        /// The platform (`std::env::consts::OS`).
        platform: String,
    },
}

impl PreflightRejection {
    /// The stable spec 08 diagnostic kind (or error code) for this rejection.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::UnsupportedImage { .. }
            | Self::ImageOnlyJob { .. }
            | Self::UnsupportedShell { .. } => "unsupported_feature",
            Self::WorkingDirectoryOutsideWorkspace { .. } => "working_directory_outside_workspace",
            Self::NoCommands { .. }
            | Self::InvalidCommand { .. }
            | Self::InvalidEnvironment { .. } => "invalid_value",
            Self::WorkspaceUnavailable { .. } => "state_io",
            Self::UnsupportedPlatform { .. } => "unsupported_platform",
        }
    }

    /// The rejection attributed to `job`. A runner's
    /// [`resolve_working_directory`](super::ports::CommandRunner::resolve_working_directory)
    /// does not know which job it checks, so its
    /// [`WorkingDirectoryOutsideWorkspace`](Self::WorkingDirectoryOutsideWorkspace)
    /// is named here; every other rejection is returned unchanged.
    #[must_use]
    pub fn for_job(self, job: &str) -> Self {
        match self {
            Self::WorkingDirectoryOutsideWorkspace { path, .. } => {
                Self::WorkingDirectoryOutsideWorkspace {
                    job: job.to_string(),
                    path,
                }
            }
            other => other,
        }
    }
}

/// Lexical checks over an attempt: image, shell, commands and working
/// directory. Touches no filesystem.
///
/// Each rule is also available on its own ([`check_image`], [`check_shell`],
/// [`check_command`], [`check_environment_entry`], [`check_working_directory`])
/// so that the plan builder reports the same rules as diagnostics for the
/// whole definition at once.
pub fn check_attempt(
    request: &AttemptRequest,
    options: ExecutionOptions,
    runner_shell: &str,
) -> Result<(), PreflightRejection> {
    let job = request.job.as_str();
    check_image(
        job,
        request.image.as_deref(),
        !request.commands.is_empty(),
        options,
    )?;
    check_shell(job, request.shell.as_deref(), runner_shell)?;
    for (index, command) in request.commands.iter().enumerate() {
        check_command(job, index, command)?;
    }
    for (name, value) in &request.environment {
        check_environment_entry(job, name, value)?;
    }
    check_working_directory(job, request.working_directory.as_deref())
}

/// The commands/image rule: a job needs commands, and a declared `image` is
/// rejected unless the caller opted in with `ignore_image` (spec 08, D5).
pub fn check_image(
    job: &str,
    image: Option<&str>,
    has_commands: bool,
    options: ExecutionOptions,
) -> Result<(), PreflightRejection> {
    if !has_commands {
        return Err(if image.is_some() {
            PreflightRejection::ImageOnlyJob {
                job: job.to_string(),
            }
        } else {
            PreflightRejection::NoCommands {
                job: job.to_string(),
            }
        });
    }
    match image {
        Some(image) if !options.ignore_image => Err(PreflightRejection::UnsupportedImage {
            job: job.to_string(),
            image: image.to_string(),
        }),
        _ => Ok(()),
    }
}

/// The shell rule: `None` means the runner's shell; any other shell is
/// rejected (the IR has no `shell` field yet).
pub fn check_shell(
    job: &str,
    shell: Option<&str>,
    runner_shell: &str,
) -> Result<(), PreflightRejection> {
    match shell {
        Some(shell) if shell != runner_shell => Err(PreflightRejection::UnsupportedShell {
            job: job.to_string(),
            requested: shell.to_string(),
            supported: runner_shell.to_string(),
        }),
        _ => Ok(()),
    }
}

/// The command rule: a command cannot contain a NUL byte.
pub fn check_command(job: &str, index: usize, command: &str) -> Result<(), PreflightRejection> {
    if command.contains('\0') {
        Err(PreflightRejection::InvalidCommand {
            job: job.to_string(),
            index,
        })
    } else {
        Ok(())
    }
}

/// The environment rule: see [`is_valid_env_entry`].
pub fn check_environment_entry(
    job: &str,
    name: &str,
    value: &str,
) -> Result<(), PreflightRejection> {
    if is_valid_env_entry(name, value) {
        Ok(())
    } else {
        Err(PreflightRejection::InvalidEnvironment {
            job: job.to_string(),
            name: name.escape_default().to_string(),
        })
    }
}

/// The lexical working-directory rule: see [`is_lexically_inside`]. The
/// symbolic-link check needs the filesystem and is the runner's
/// ([`CommandRunner::resolve_working_directory`](super::ports::CommandRunner::resolve_working_directory)).
pub fn check_working_directory(
    job: &str,
    working_directory: Option<&str>,
) -> Result<(), PreflightRejection> {
    match working_directory {
        Some(dir) if !is_lexically_inside(dir) => {
            Err(PreflightRejection::WorkingDirectoryOutsideWorkspace {
                job: job.to_string(),
                path: dir.to_string(),
            })
        }
        _ => Ok(()),
    }
}

/// Whether an environment entry can be passed to a process unchanged: a
/// non-empty name without `=` or NUL, and a value without NUL (spec 08,
/// supported IR subset, `environment`).
pub fn is_valid_env_entry(name: &str, value: &str) -> bool {
    !name.is_empty() && !name.contains(['=', '\0']) && !value.contains('\0')
}

/// Whether a relative path stays inside its root without following links:
/// it is not absolute (on any platform's spelling) and no `..` climbs above
/// the start.
pub fn is_lexically_inside(path: &str) -> bool {
    if path.contains('\0') || path.starts_with('/') || path.starts_with('\\') {
        return false;
    }
    let mut depth: usize = 0;
    for component in Path::new(path).components() {
        match component {
            Component::Prefix(_) | Component::RootDir => return false,
            Component::CurDir => {}
            Component::ParentDir => match depth.checked_sub(1) {
                Some(d) => depth = d,
                None => return false,
            },
            Component::Normal(_) => depth += 1,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> AttemptRequest {
        AttemptRequest {
            job: "build".into(),
            attempt: 1,
            workspace_root: PathBuf::from("/ws"),
            working_directory: None,
            image: None,
            shell: None,
            commands: vec!["true".into()],
            environment: Vec::new(),
            timeout: Duration::from_secs(1),
            output_limits: super::super::step::OutputLimits::default(),
        }
    }

    #[test]
    fn lexical_paths() {
        for ok in ["", ".", "sub", "sub/dir", "a/../b", "./a/./b", "a/b/../.."] {
            assert!(is_lexically_inside(ok), "{ok} should be inside");
        }
        for bad in ["..", "../x", "a/../../x", "/abs", "\\abs", "a/../.."] {
            assert!(!is_lexically_inside(bad), "{bad} should be outside");
        }
    }

    #[test]
    fn accepts_a_plain_job() {
        assert_eq!(
            check_attempt(&request(), ExecutionOptions::default(), DEFAULT_SHELL),
            Ok(())
        );
    }

    #[test]
    fn rejects_image_without_opt_in() {
        let mut r = request();
        r.image = Some("rust:1.75".into());
        let err = check_attempt(&r, ExecutionOptions::default(), DEFAULT_SHELL).unwrap_err();
        assert!(matches!(err, PreflightRejection::UnsupportedImage { .. }));
        assert_eq!(err.kind(), "unsupported_feature");
        assert_eq!(
            check_attempt(&r, ExecutionOptions { ignore_image: true }, DEFAULT_SHELL),
            Ok(())
        );
    }

    #[test]
    fn rejects_image_only_job_even_with_opt_in() {
        let mut r = request();
        r.image = Some("rust:1.75".into());
        r.commands.clear();
        let err =
            check_attempt(&r, ExecutionOptions { ignore_image: true }, DEFAULT_SHELL).unwrap_err();
        assert!(matches!(err, PreflightRejection::ImageOnlyJob { .. }));
    }

    #[test]
    fn rejects_other_shells_escapes_and_nul() {
        let mut r = request();
        r.shell = Some("/bin/bash".into());
        assert_eq!(
            check_attempt(&r, ExecutionOptions::default(), DEFAULT_SHELL)
                .unwrap_err()
                .kind(),
            "unsupported_feature"
        );

        let mut r = request();
        r.working_directory = Some("../outside".into());
        assert_eq!(
            check_attempt(&r, ExecutionOptions::default(), DEFAULT_SHELL)
                .unwrap_err()
                .kind(),
            "working_directory_outside_workspace"
        );

        for (name, value) in [("", "v"), ("A=B", "v"), ("A\0", "v"), ("OK", "v\0")] {
            let mut r = request();
            r.environment = vec![("FINE".into(), "x".into()), (name.into(), value.into())];
            let err = check_attempt(&r, ExecutionOptions::default(), DEFAULT_SHELL).unwrap_err();
            assert!(
                matches!(err, PreflightRejection::InvalidEnvironment { .. }),
                "{name:?}={value:?}"
            );
            assert_eq!(err.kind(), "invalid_value");
        }

        let mut r = request();
        r.commands = vec!["echo ok".into(), "echo \0".into()];
        assert_eq!(
            check_attempt(&r, ExecutionOptions::default(), DEFAULT_SHELL),
            Err(PreflightRejection::InvalidCommand {
                job: "build".into(),
                index: 1
            })
        );
    }
}
