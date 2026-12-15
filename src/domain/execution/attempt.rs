//! Running one attempt of a job: its steps, sequentially.

use super::cancel::CancellationToken;
use super::output::{OutputSink, StepEnd};
use super::ports::CommandRunner;
use super::preflight::{check_attempt, AttemptRequest, ExecutionOptions, PreflightRejection};
use super::step::{StepOutcome, StepRequest, StepRequestParts, StepStatus};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant, SystemTime};

/// Terminal status of an attempt (the job status values of spec 08 that an
/// attempt can end with).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptStatus {
    /// Every step exited 0.
    Succeeded,
    /// A step exited non-zero, was killed by a signal, or could not be
    /// spawned.
    Failed,
    /// The attempt exceeded the job timeout.
    TimedOut,
    /// Stopped because the run was cancelled.
    Cancelled,
    /// Ferrous failed around the job (output could not be read or stored).
    Error,
}

/// What happened in one attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptOutcome {
    /// Job name.
    pub job: String,
    /// 1-based attempt number.
    pub attempt: u32,
    /// Terminal status.
    pub status: AttemptStatus,
    /// One outcome per command, in order; steps after the first one that did
    /// not succeed are [`StepStatus::NotRun`].
    pub steps: Vec<StepOutcome>,
    /// When the attempt started.
    pub started_at: SystemTime,
    /// Wall-clock duration.
    pub duration: Duration,
}

impl AttemptOutcome {
    /// The first step that did not succeed (the failure attribution), if any.
    pub fn first_unsuccessful_step(&self) -> Option<&StepOutcome> {
        self.steps
            .iter()
            .find(|s| !s.status.is_success() && s.status != StepStatus::NotRun)
    }
}

/// Run one attempt of a job.
///
/// Every preflight check (platform, image, shell, commands, environment,
/// working directory lexically and through symbolic links) runs first; a rejection returns
/// `Err` and nothing is spawned. Then each command runs as its own step, in
/// order, under the job's timeout (shared by all steps of the attempt). The
/// first step that does not succeed ends the attempt and the remaining steps
/// are `not_run`. Retries are the scheduler's concern (#99).
pub async fn run_attempt(
    runner: &dyn CommandRunner,
    request: &AttemptRequest,
    options: ExecutionOptions,
    cancel: &CancellationToken,
    output: &dyn OutputSink,
) -> Result<AttemptOutcome, PreflightRejection> {
    runner.check_platform()?;
    check_attempt(request, options, runner.shell())?;
    let working_directory = runner
        .resolve_working_directory(
            &request.workspace_root,
            request.working_directory.as_deref(),
        )
        .await
        .map_err(|rejection| rejection.for_job(&request.job))?;

    let started_at = SystemTime::now();
    let start = Instant::now();
    let mut steps = Vec::with_capacity(request.commands.len());
    let mut status = AttemptStatus::Succeeded;

    for (index, command) in request.commands.iter().enumerate() {
        let outcome = if status != AttemptStatus::Succeeded {
            StepOutcome::not_started(index, command, StepStatus::NotRun)
        } else if cancel.is_cancelled() {
            status = AttemptStatus::Cancelled;
            StepOutcome::not_started(index, command, StepStatus::NotRun)
        } else {
            let remaining = request.timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                status = AttemptStatus::TimedOut;
                StepOutcome::not_started(index, command, StepStatus::TimedOut)
            } else {
                let step = StepRequest::new(StepRequestParts {
                    job: request.job.clone(),
                    attempt: request.attempt,
                    index,
                    command: command.clone(),
                    working_directory: working_directory.clone(),
                    environment: step_environment(&request.environment, index),
                    timeout: remaining,
                    output_limits: request.output_limits,
                });
                let outcome = runner.run_step(&step, cancel, output).await;
                status = attempt_status_after(&outcome);
                outcome
            }
        };
        let outcome = report_step_end(output, request, outcome).await;
        if outcome.output_error.is_some() {
            status = AttemptStatus::Error;
        }
        steps.push(outcome);
    }

    Ok(AttemptOutcome {
        job: request.job.clone(),
        attempt: request.attempt,
        status,
        steps,
        started_at,
        duration: start.elapsed(),
    })
}

/// Tell the sink that a step ended. A sink that cannot record the end (run
/// state could not be written) sets the step's `output_error`, which ends the
/// attempt with status `error` like any other lost output.
async fn report_step_end(
    output: &dyn OutputSink,
    request: &AttemptRequest,
    mut outcome: StepOutcome,
) -> StepOutcome {
    let end = StepEnd {
        job: &request.job,
        attempt: request.attempt,
        outcome: &outcome,
    };
    if let Err(error) = output.step_finished(end).await {
        outcome.output_error.get_or_insert(error.to_string());
    }
    outcome
}

/// The attempt's environment plus the per-step reserved variable
/// `FERROUS_STEP`, appended last so that nothing overrides it (spec 08,
/// "Environment", level 6). The caller resolves every other level, including
/// the other reserved variables, which are the same for all steps.
fn step_environment(environment: &[(String, String)], index: usize) -> Vec<(String, String)> {
    let mut step = Vec::with_capacity(environment.len() + 1);
    step.extend_from_slice(environment);
    step.push((STEP_ENV.to_string(), index.to_string()));
    step
}

/// Name of the reserved variable holding the 0-based step index.
pub const STEP_ENV: &str = "FERROUS_STEP";

/// The attempt status after `step`. An output error wins over every step
/// status, including `timed_out` and `cancelled`: the attempt's output is
/// incomplete, so Ferrous failed around the job (`error`), and an `error`
/// attempt is never retried (spec 08, "Retry and flaky jobs"). The step keeps
/// its own status for attribution.
fn attempt_status_after(step: &StepOutcome) -> AttemptStatus {
    if step.output_error.is_some() {
        return AttemptStatus::Error;
    }
    match step.status {
        StepStatus::Succeeded => AttemptStatus::Succeeded,
        StepStatus::Failed | StepStatus::SpawnFailed => AttemptStatus::Failed,
        StepStatus::TimedOut => AttemptStatus::TimedOut,
        StepStatus::Cancelled | StepStatus::NotRun => AttemptStatus::Cancelled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::execution::output::DiscardOutput;
    use crate::domain::execution::preflight::DEFAULT_SHELL;
    use crate::domain::execution::step::OutputLimits;
    use async_trait::async_trait;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    /// A runner that maps commands to statuses without spawning anything.
    #[derive(Default)]
    struct ScriptedRunner {
        calls: Mutex<Vec<String>>,
        unsupported: bool,
    }

    #[async_trait]
    impl CommandRunner for ScriptedRunner {
        fn shell(&self) -> &str {
            DEFAULT_SHELL
        }

        fn check_platform(&self) -> Result<(), PreflightRejection> {
            if self.unsupported {
                Err(PreflightRejection::UnsupportedPlatform {
                    platform: "test".into(),
                })
            } else {
                Ok(())
            }
        }

        async fn resolve_working_directory(
            &self,
            root: &Path,
            relative: Option<&str>,
        ) -> Result<PathBuf, PreflightRejection> {
            Ok(root.join(relative.unwrap_or("")))
        }

        async fn run_step(
            &self,
            request: &StepRequest,
            cancel: &CancellationToken,
            _output: &dyn OutputSink,
        ) -> StepOutcome {
            self.calls
                .lock()
                .unwrap()
                .push(request.command().to_string());
            let (status, code) = match request.command() {
                "ok" => (StepStatus::Succeeded, Some(0)),
                "fail" => (StepStatus::Failed, Some(2)),
                "spawn" => (StepStatus::SpawnFailed, None),
                "timeout" => (StepStatus::TimedOut, None),
                "cancel" => {
                    cancel.cancel();
                    (StepStatus::Cancelled, None)
                }
                other => panic!("unexpected command {other}"),
            };
            let mut outcome = StepOutcome::not_started(request.index(), request.command(), status);
            outcome.exit_code = code;
            outcome
        }
    }

    fn request(commands: &[&str]) -> AttemptRequest {
        AttemptRequest {
            job: "job".into(),
            attempt: 1,
            workspace_root: PathBuf::from("/ws"),
            working_directory: None,
            image: None,
            shell: None,
            commands: commands.iter().map(|c| (*c).to_string()).collect(),
            environment: Vec::new(),
            timeout: Duration::from_secs(60),
            output_limits: OutputLimits::default(),
        }
    }

    async fn run(runner: &ScriptedRunner, commands: &[&str]) -> AttemptOutcome {
        run_attempt(
            runner,
            &request(commands),
            ExecutionOptions::default(),
            &CancellationToken::new(),
            &DiscardOutput,
        )
        .await
        .expect("preflight passes")
    }

    fn statuses(outcome: &AttemptOutcome) -> Vec<StepStatus> {
        outcome.steps.iter().map(|s| s.status).collect()
    }

    #[tokio::test]
    async fn all_steps_succeed() {
        let runner = ScriptedRunner::default();
        let outcome = run(&runner, &["ok", "ok"]).await;
        assert_eq!(outcome.status, AttemptStatus::Succeeded);
        assert_eq!(statuses(&outcome), [StepStatus::Succeeded; 2]);
        assert!(outcome.first_unsuccessful_step().is_none());
    }

    #[tokio::test]
    async fn the_first_failure_stops_the_attempt() {
        let runner = ScriptedRunner::default();
        let outcome = run(&runner, &["ok", "fail", "ok"]).await;
        assert_eq!(outcome.status, AttemptStatus::Failed);
        assert_eq!(
            statuses(&outcome),
            [
                StepStatus::Succeeded,
                StepStatus::Failed,
                StepStatus::NotRun
            ]
        );
        assert_eq!(*runner.calls.lock().unwrap(), ["ok", "fail"]);
        assert_eq!(outcome.first_unsuccessful_step().unwrap().index, 1);
    }

    #[tokio::test]
    async fn distinct_terminal_statuses() {
        for (command, expected) in [
            ("spawn", AttemptStatus::Failed),
            ("timeout", AttemptStatus::TimedOut),
            ("cancel", AttemptStatus::Cancelled),
        ] {
            let runner = ScriptedRunner::default();
            let outcome = run(&runner, &[command, "ok"]).await;
            assert_eq!(outcome.status, expected, "{command}");
            assert_eq!(outcome.steps[1].status, StepStatus::NotRun);
        }
    }

    #[test]
    fn each_step_gets_its_own_ferrous_step_last() {
        let env = vec![(STEP_ENV.to_string(), "spoofed".to_string())];
        let step = step_environment(&env, 2);
        assert_eq!(
            step.last(),
            Some(&(STEP_ENV.to_string(), "2".to_string())),
            "the reserved value comes last and wins"
        );
    }

    #[tokio::test]
    async fn a_cancelled_token_runs_nothing() {
        let runner = ScriptedRunner::default();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let outcome = run_attempt(
            &runner,
            &request(&["ok"]),
            ExecutionOptions::default(),
            &cancel,
            &DiscardOutput,
        )
        .await
        .unwrap();
        assert_eq!(outcome.status, AttemptStatus::Cancelled);
        assert_eq!(statuses(&outcome), [StepStatus::NotRun]);
        assert!(runner.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn preflight_rejections_spawn_nothing() {
        let runner = ScriptedRunner {
            unsupported: true,
            ..ScriptedRunner::default()
        };
        let err = run_attempt(
            &runner,
            &request(&["ok"]),
            ExecutionOptions::default(),
            &CancellationToken::new(),
            &DiscardOutput,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), "unsupported_platform");

        let runner = ScriptedRunner::default();
        let mut r = request(&["ok"]);
        r.image = Some("alpine".into());
        let err = run_attempt(
            &runner,
            &r,
            ExecutionOptions::default(),
            &CancellationToken::new(),
            &DiscardOutput,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PreflightRejection::UnsupportedImage { .. }));
        assert!(runner.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn output_errors_end_the_attempt_with_error() {
        struct BrokenSinkRunner;
        #[async_trait]
        impl CommandRunner for BrokenSinkRunner {
            fn shell(&self) -> &str {
                DEFAULT_SHELL
            }
            fn check_platform(&self) -> Result<(), PreflightRejection> {
                Ok(())
            }
            async fn resolve_working_directory(
                &self,
                root: &Path,
                _relative: Option<&str>,
            ) -> Result<PathBuf, PreflightRejection> {
                Ok(root.to_path_buf())
            }
            async fn run_step(
                &self,
                request: &StepRequest,
                _cancel: &CancellationToken,
                _output: &dyn OutputSink,
            ) -> StepOutcome {
                let status = match request.command() {
                    "timeout" => StepStatus::TimedOut,
                    "cancel" => StepStatus::Cancelled,
                    _ => StepStatus::Succeeded,
                };
                let mut outcome =
                    StepOutcome::not_started(request.index(), request.command(), status);
                outcome.output_error = Some("disk full".into());
                outcome
            }
        }
        let outcome = run_attempt(
            &BrokenSinkRunner,
            &request(&["a", "b"]),
            ExecutionOptions::default(),
            &CancellationToken::new(),
            &DiscardOutput,
        )
        .await
        .unwrap();
        assert_eq!(outcome.status, AttemptStatus::Error);
        assert_eq!(outcome.steps[1].status, StepStatus::NotRun);

        // Output loss wins over a timeout or cancellation of the same step
        // (spec 08, "Retry and flaky jobs"): the attempt is `error`, which
        // is never retried, while the step keeps its own status.
        for (command, step_status) in [
            ("timeout", StepStatus::TimedOut),
            ("cancel", StepStatus::Cancelled),
        ] {
            let outcome = run_attempt(
                &BrokenSinkRunner,
                &request(&[command, "b"]),
                ExecutionOptions::default(),
                &CancellationToken::new(),
                &DiscardOutput,
            )
            .await
            .unwrap();
            assert_eq!(outcome.status, AttemptStatus::Error, "{command}");
            assert_eq!(outcome.steps[0].status, step_status);
            assert_eq!(outcome.steps[1].status, StepStatus::NotRun);
        }
    }
}
