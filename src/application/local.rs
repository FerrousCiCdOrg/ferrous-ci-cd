//! Local composition root (spec 08, "Layer mapping"; spec 01, "Composition
//! Root Exception").
//!
//! [`LocalApplication`] wires the local adapters — [`HostProcessRunner`],
//! [`FileRunStore`] under `<workspace>/.ferrous/state/` and
//! [`FsWorkspaceInspector`] — into the run state use cases
//! ([`RunStateService`], [`RunQueries`]) for one workspace. It is the local
//! counterpart of [`Application::new`](super::Application::new) and, like it,
//! the only place where this layer names infrastructure types. It never
//! loads the server configuration (`config.yaml`, database, JWT): a local run
//! needs no daemon, container engine, database or server.
//!
//! Every client (the CLI today, MCP and TUI later) starts and inspects runs
//! through it, so the definition lookup, plan options and error codes are
//! the same everywhere.

use super::dto::run::{ErrorCode, LocalError};
use super::use_cases::local_run::CoordinatorSettings;
use super::use_cases::run_state::{
    ActiveRun, LocalRunError, RunQueries, RunStateService, StartRun,
};
use crate::domain::execution::{
    Caller, CommandRunner, DiagnosticKind, ExecutionPlan, PlanOptions, RunEvent, RunMode,
};
use crate::domain::value_objects::pipeline_config::PipelineConfig;
use crate::infrastructure::git::FsWorkspaceInspector;
use crate::infrastructure::pipeline_source::{self, PipelineFormat};
use crate::infrastructure::process::HostProcessRunner;
use crate::infrastructure::storage::{local_host_name, FileRunStore};
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

pub use super::use_cases::run_state::CancelOutcome;
/// The domain types local clients render, re-exported so that presentation
/// adapters depend on the application layer only (spec 01).
pub use crate::domain::execution::{
    run::AttemptRun,
    store::{LogRange, LogSlice, LogSliceRequest, MAX_LOG_SLICE_BYTES, MAX_TAIL_LINES},
    CancelLevel, CancellationToken, DefinitionIdentity, Diagnostic, JobStatus, OutputStream, Run,
    RunEventRecord, RunEventType, RunId, RunState, Severity, StepRunStatus,
};

/// Where `run` looks for a definition when none is named, relative to the
/// workspace root. Exactly one of them may exist.
pub const DEFAULT_DEFINITIONS: [&str; 4] = [
    ".ferrous/pipeline.yaml",
    ".ferrous/pipeline.yml",
    ".ferrous/pipeline.toml",
    ".ferrous/pipeline.json",
];

impl From<LocalRunError> for LocalError {
    fn from(error: LocalRunError) -> Self {
        let mut local = Self::new(ErrorCode::parse(error.code()), error.to_string());
        local.run_id = error.run_id();
        if let LocalRunError::Refused { rejection, .. } = &error {
            if let Some(kind) = DiagnosticKind::of_rejection(rejection) {
                local.diagnostics = vec![Diagnostic::error(kind, rejection.to_string())];
            }
        }
        local
    }
}

/// A definition file read and lowered to the IR by the #83 front-ends.
#[derive(Debug, Clone)]
pub struct LoadedDefinition {
    /// Canonical absolute path.
    pub path: PathBuf,
    /// The path relative to the workspace root, `/`-separated.
    pub relative: String,
    /// The file's bytes.
    pub bytes: Vec<u8>,
    /// The validated IR.
    pub config: PipelineConfig,
}

impl LoadedDefinition {
    /// The definition identity of the run (spec 08, "Definition and graph
    /// identity").
    pub fn identity(&self) -> DefinitionIdentity {
        DefinitionIdentity::new(self.relative.clone(), &self.bytes, &self.config)
    }
}

/// What a client asks of a new run.
#[derive(Debug, Clone)]
pub struct RunOptions {
    /// Jobs to run (`--job`); empty means all.
    pub select: Vec<String>,
    /// Run jobs that declare an `image` on the host (`--ignore-image`).
    pub ignore_image: bool,
    /// The concurrency limit; `None` is the host's available parallelism.
    pub max_parallel: Option<NonZeroUsize>,
    /// The starting client.
    pub caller: Caller,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            select: Vec::new(),
            ignore_image: false,
            max_parallel: None,
            caller: Caller::Cli,
        }
    }
}

/// Read a definition file and lower it to the validated IR with the #83
/// loaders (no second parser).
///
/// # Errors
///
/// `definition_not_found` when the file does not exist;
/// `invalid_definition` (with an `ir_invalid` diagnostic) when it has an
/// unsupported extension, is not UTF-8, does not parse or does not validate;
/// `invalid_argument` when the path is a directory; `state_io` when it
/// cannot be read.
pub async fn read_definition(path: &Path) -> Result<(Vec<u8>, PipelineConfig), LocalError> {
    // A directory is a mistaken argument, not a filesystem failure.
    if tokio::fs::metadata(path).await.is_ok_and(|m| m.is_dir()) {
        return Err(LocalError::new(
            ErrorCode::InvalidArgument,
            format!(
                "pipeline definition '{}' is a directory, not a file",
                path.display()
            ),
        ));
    }
    let bytes = tokio::fs::read(path).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            LocalError::new(
                ErrorCode::DefinitionNotFound,
                format!("pipeline definition '{}' not found", path.display()),
            )
        } else {
            LocalError::new(
                ErrorCode::StateIo,
                format!("cannot read pipeline definition '{}': {e}", path.display()),
            )
        }
    })?;
    let invalid = |message: String| {
        LocalError::new(
            ErrorCode::InvalidDefinition,
            format!("invalid pipeline definition '{}'", path.display()),
        )
        .with_diagnostics(vec![Diagnostic::error(DiagnosticKind::IrInvalid, message)])
    };
    let format = PipelineFormat::from_path(path).map_err(|e| invalid(e.to_string()))?;
    let text =
        std::str::from_utf8(&bytes).map_err(|e| invalid(format!("the file is not UTF-8: {e}")))?;
    let config = pipeline_source::from_str(text, format).map_err(|e| invalid(e.to_string()))?;
    Ok((bytes, config))
}

/// The local adapters of one workspace.
#[derive(Debug, Clone)]
pub struct LocalApplication {
    root: PathBuf,
    store: Arc<FileRunStore>,
    inspector: Arc<FsWorkspaceInspector>,
    runner: Arc<HostProcessRunner>,
}

impl LocalApplication {
    /// The workspace that contains `dir` (spec 08, "Workspace"): the top of
    /// its Git working tree, or `dir` itself without one.
    ///
    /// # Errors
    ///
    /// `state_io` when `dir` cannot be resolved.
    pub async fn open(dir: &Path) -> Result<Self, LocalError> {
        let dir = dir.to_path_buf();
        let root = tokio::task::spawn_blocking(move || FsWorkspaceInspector::resolve_root(&dir))
            .await
            .map_err(|e| LocalError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|e| LocalError::new(ErrorCode::StateIo, e.to_string()))?;
        Ok(Self::with_runner(root, HostProcessRunner::new()))
    }

    /// The adapters of the workspace at `root` (canonical) with `runner`.
    pub fn with_runner(root: PathBuf, runner: HostProcessRunner) -> Self {
        Self {
            store: Arc::new(FileRunStore::new(&root)),
            inspector: Arc::new(FsWorkspaceInspector::new()),
            runner: Arc::new(runner),
            root,
        }
    }

    /// The canonical workspace root.
    pub fn workspace_root(&self) -> &Path {
        &self.root
    }

    /// The read-side use cases (get, list, events, logs, cancel).
    pub fn queries(&self) -> RunQueries {
        RunQueries::new(Arc::clone(&self.store) as Arc<_>)
    }

    /// Load the definition `file` (relative to `cwd`), or the default one
    /// ([`DEFAULT_DEFINITIONS`]) when `file` is `None`.
    ///
    /// # Errors
    ///
    /// As [`read_definition`]; `invalid_argument` when `file` is outside
    /// the workspace or several default definitions exist.
    pub async fn load_definition(
        &self,
        file: Option<&Path>,
        cwd: &Path,
    ) -> Result<LoadedDefinition, LocalError> {
        let path = match file {
            Some(file) => cwd.join(file),
            None => self.default_definition().await?,
        };
        let canonical = match tokio::fs::canonicalize(&path).await {
            Ok(canonical) => canonical,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(LocalError::new(
                    ErrorCode::DefinitionNotFound,
                    format!("pipeline definition '{}' not found", path.display()),
                ));
            }
            Err(e) => {
                return Err(LocalError::new(
                    ErrorCode::StateIo,
                    format!("cannot resolve '{}': {e}", path.display()),
                ));
            }
        };
        let relative = canonical
            .strip_prefix(&self.root)
            .map_err(|_| {
                LocalError::new(
                    ErrorCode::InvalidArgument,
                    format!(
                        "pipeline definition '{}' is outside the workspace '{}'",
                        canonical.display(),
                        self.root.display()
                    ),
                )
            })?
            .components()
            .filter_map(|c| match c {
                Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/");
        let (bytes, config) = read_definition(&canonical).await?;
        Ok(LoadedDefinition {
            path: canonical,
            relative,
            bytes,
            config,
        })
    }

    async fn default_definition(&self) -> Result<PathBuf, LocalError> {
        let mut found = Vec::new();
        for candidate in DEFAULT_DEFINITIONS {
            let path = self.root.join(candidate);
            if tokio::fs::try_exists(&path).await.unwrap_or(false) {
                found.push(path);
            }
        }
        match found.len() {
            1 => Ok(found.remove(0)),
            0 => Err(LocalError::new(
                ErrorCode::DefinitionNotFound,
                format!(
                    "no pipeline definition given and none of {} exists in '{}'",
                    DEFAULT_DEFINITIONS.join(", "),
                    self.root.display()
                ),
            )),
            _ => Err(LocalError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "several default pipeline definitions exist ({}); name one",
                    found
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )),
        }
    }

    /// Check the platform and build the plan of a new run. Nothing is
    /// persisted or spawned.
    ///
    /// # Errors
    ///
    /// `unsupported_platform`; `invalid_definition` or `invalid_argument`
    /// with every plan diagnostic.
    pub async fn prepare(
        &self,
        definition: &LoadedDefinition,
        options: RunOptions,
    ) -> Result<StartRun, LocalError> {
        self.runner.check_platform().map_err(|rejection| {
            LocalError::new(ErrorCode::UnsupportedPlatform, rejection.to_string())
        })?;
        let root = self.root.clone();
        let branch =
            tokio::task::spawn_blocking(move || FsWorkspaceInspector::current_branch(&root))
                .await
                .map_err(|e| LocalError::new(ErrorCode::Internal, e.to_string()))?;
        let plan_options = PlanOptions {
            event: RunEvent::Manual,
            branch,
            select: options.select,
            ignore_image: options.ignore_image,
            mode: RunMode::Validate,
        };
        let plan = ExecutionPlan::build(&definition.config, &plan_options)?;
        let mut settings = CoordinatorSettings::new(&self.root);
        if let Some(max_parallel) = options.max_parallel {
            settings = settings.with_max_parallel(max_parallel);
        }
        Ok(StartRun {
            plan,
            caller: options.caller,
            definition: definition.identity(),
            settings,
            parent_run_id: None,
        })
    }

    /// Allocate and persist the run (queued), owned by this process. The
    /// returned run's ID is the first thing a client reports.
    ///
    /// # Errors
    ///
    /// `workspace_busy` (with the active run's ID), `state_io`.
    pub async fn begin(&self, start: StartRun) -> Result<ActiveRun, LocalError> {
        let service = RunStateService::new(
            Arc::clone(&self.store) as Arc<_>,
            Arc::clone(&self.inspector) as Arc<_>,
            local_host_name(),
        );
        Ok(service
            .begin(Arc::clone(&self.runner) as Arc<dyn CommandRunner>, start)
            .await?)
    }
}

// Backed by the real file store and inspector; host execution is Unix-only
// (D11).
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::domain::execution::{CancellationToken, RunState};

    fn write(root: &Path, relative: &str, text: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    const PIPELINE: &str = "version: '1.0'\ntriggers:\n  - type: Manual\nstages:\n  - name: test\n    jobs:\n      - name: hello\n        commands: ['echo hello > out.txt']\n";

    async fn open(dir: &Path) -> LocalApplication {
        LocalApplication::open(dir).await.unwrap()
    }

    #[tokio::test]
    async fn the_default_definition_runs_without_any_server_configuration() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), ".ferrous/pipeline.yaml", PIPELINE);
        let app = open(dir.path()).await;
        let definition = app.load_definition(None, dir.path()).await.unwrap();
        assert_eq!(definition.relative, ".ferrous/pipeline.yaml");
        let start = app
            .prepare(&definition, RunOptions::default())
            .await
            .unwrap();
        let run = app
            .begin(start)
            .await
            .unwrap()
            .execute(&CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(run.status(), RunState::Succeeded);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("out.txt")).unwrap(),
            "hello\n"
        );
        let latest = app.queries().get("latest").await.unwrap();
        assert_eq!(latest.run_id(), run.run_id());
    }

    #[tokio::test]
    async fn definition_errors_have_their_codes() {
        let dir = tempfile::tempdir().unwrap();
        let app = open(dir.path()).await;
        let missing = app.load_definition(None, dir.path()).await.unwrap_err();
        assert_eq!(missing.code, ErrorCode::DefinitionNotFound);
        let missing = app
            .load_definition(Some(Path::new("nope.yaml")), dir.path())
            .await
            .unwrap_err();
        assert_eq!(missing.code, ErrorCode::DefinitionNotFound);

        write(dir.path(), "bad.yaml", "version: '1.0'\nstages: []\n");
        let bad = app
            .load_definition(Some(Path::new("bad.yaml")), dir.path())
            .await
            .unwrap_err();
        assert_eq!(bad.code, ErrorCode::InvalidDefinition);
        assert_eq!(bad.diagnostics[0].kind, DiagnosticKind::IrInvalid);

        write(dir.path(), ".ferrous/pipeline.yaml", PIPELINE);
        write(dir.path(), ".ferrous/pipeline.json", "{}");
        let several = app.load_definition(None, dir.path()).await.unwrap_err();
        assert_eq!(several.code, ErrorCode::InvalidArgument);

        let directory = app
            .load_definition(Some(Path::new(".ferrous")), dir.path())
            .await
            .unwrap_err();
        assert_eq!(directory.code, ErrorCode::InvalidArgument);
        assert_eq!(
            read_definition(&dir.path().join(".ferrous"))
                .await
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgument
        );

        let outside = tempfile::tempdir().unwrap();
        write(outside.path(), "p.yaml", PIPELINE);
        let error = app
            .load_definition(Some(&outside.path().join("p.yaml")), dir.path())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidArgument);
    }

    #[tokio::test]
    async fn plan_errors_and_unknown_jobs_are_reported_with_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "p.yaml",
            &PIPELINE.replace(
                "        commands",
                "        image: rust:1\n        commands",
            ),
        );
        let app = open(dir.path()).await;
        let definition = app
            .load_definition(Some(Path::new("p.yaml")), dir.path())
            .await
            .unwrap();
        let error = app
            .prepare(&definition, RunOptions::default())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidDefinition);
        assert_eq!(
            error.diagnostics[0].kind,
            DiagnosticKind::UnsupportedFeature
        );

        let start = app
            .prepare(
                &definition,
                RunOptions {
                    ignore_image: true,
                    ..RunOptions::default()
                },
            )
            .await
            .unwrap();
        assert!(start.plan.options().ignore_image);

        let error = app
            .prepare(
                &definition,
                RunOptions {
                    ignore_image: true,
                    select: vec!["nope".into()],
                    ..RunOptions::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidArgument);
        assert!(error
            .diagnostics
            .iter()
            .any(|d| d.kind == DiagnosticKind::UnknownJobSelected && d.is_error()));
    }
}
