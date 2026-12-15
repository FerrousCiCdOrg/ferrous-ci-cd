//! Workflow tests for the scheduler (#99, spec 08): a validated pipeline is
//! planned and executed by the application coordinator over the real host
//! runner.
//!
//! Every Unix test runs real `/bin/sh` commands in a temporary workspace.
//! Ordering and overlap are proven with marker files written by the commands
//! themselves (a job checks that its prerequisite's marker exists, two jobs
//! wait for each other's ready file), not with timing assumptions; waits have
//! generous bounds so that slow CI runners do not flake.

use ferrous_ci_cd::application::use_cases::local_run::{CoordinatorSettings, LocalRunCoordinator};
use ferrous_ci_cd::domain::execution::{
    CancellationToken, DiagnosticKind, ExecutionPlan, InMemoryObserver, PlanOptions,
};
use ferrous_ci_cd::domain::value_objects::pipeline_config::{Job, PipelineConfig, Stage, Trigger};
use ferrous_ci_cd::infrastructure::process::HostProcessRunner;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

fn job(name: &str, commands: &[&str]) -> Job {
    let mut job = Job::new(name.into());
    job.commands = commands.iter().map(|c| (*c).to_string()).collect();
    job
}

fn stage(name: &str, parallel: bool, jobs: Vec<Job>) -> Stage {
    let mut stage = Stage::new(name.into(), jobs);
    stage.parallel = parallel;
    stage
}

fn pipeline(stages: Vec<Stage>) -> PipelineConfig {
    PipelineConfig::new(stages, vec![Trigger::Manual])
}

fn plan(stages: Vec<Stage>) -> ExecutionPlan {
    ExecutionPlan::build(&pipeline(stages), &PlanOptions::default()).expect("valid plan")
}

/// A runner with short grace and drain periods so termination stays fast.
fn runner() -> Arc<HostProcessRunner> {
    Arc::new(
        HostProcessRunner::new()
            .with_kill_grace(Duration::from_millis(300))
            .with_drain_timeout(Duration::from_millis(500)),
    )
}

fn coordinator(root: &Path, max_parallel: usize) -> LocalRunCoordinator {
    LocalRunCoordinator::new(
        runner(),
        CoordinatorSettings::new(root).with_max_parallel(NonZeroUsize::new(max_parallel).unwrap()),
    )
}

#[test]
fn invalid_dags_and_unsupported_semantics_are_rejected_before_any_spawn() {
    let workspace = tempfile::tempdir().unwrap();
    let marker = workspace.path().join("spawned");
    let touch = format!("touch '{}'", marker.display());
    let mut image = job("image", &[&touch]);
    image.image = Some("rust:1.75".into());
    let config = pipeline(vec![
        stage(
            "check",
            false,
            vec![
                {
                    let mut lint = job("lint", &[&touch]);
                    lint.needs = vec!["fmt".into()];
                    lint
                },
                job("fmt", &[&touch]),
            ],
        ),
        stage("build", true, vec![image]),
    ]);
    let rejected = ExecutionPlan::build(&config, &PlanOptions::default()).unwrap_err();
    let kinds: Vec<_> = rejected.errors().map(|d| d.kind).collect();
    assert_eq!(
        kinds,
        [
            DiagnosticKind::NeedsForwardInSequentialStage,
            DiagnosticKind::UnsupportedFeature
        ],
        "every error is reported, not only the first"
    );

    let mut cyclic = pipeline(vec![stage(
        "s",
        true,
        vec![job("a", &[&touch]), job("b", &[&touch])],
    )]);
    cyclic.stages[0].jobs[0].needs = vec!["b".into()];
    cyclic.stages[0].jobs[1].needs = vec!["a".into()];
    let rejected = ExecutionPlan::build(&cyclic, &PlanOptions::default()).unwrap_err();
    assert_eq!(rejected.diagnostics[0].kind, DiagnosticKind::IrInvalid);

    // No plan exists, so nothing could have been spawned.
    assert!(!marker.exists());
}

#[cfg(not(unix))]
#[tokio::test]
async fn non_unix_platforms_refuse_the_run_before_spawning() {
    let workspace = tempfile::tempdir().unwrap();
    let err = coordinator(workspace.path(), 2)
        .execute(
            &plan(vec![stage("s", false, vec![job("a", &["echo hi"])])]),
            &CancellationToken::new(),
            Arc::new(ferrous_ci_cd::domain::execution::DiscardOutput),
            Arc::new(InMemoryObserver::new()),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind(), "unsupported_platform");
}

#[cfg(unix)]
mod unix {
    use super::*;
    use ferrous_ci_cd::application::use_cases::local_run::RunReport;
    use ferrous_ci_cd::domain::execution::{
        BoundedOutput, ExecutionEvent, JobStatus, OutputLimits, PreflightRejection, RunStatus,
        SkipReason,
    };
    use ferrous_ci_cd::domain::value_objects::pipeline_config::WhenCondition;
    use std::time::Instant;

    fn when_status(mut job: Job, status: &str) -> Job {
        job.when = Some(WhenCondition {
            branch: None,
            event: None,
            status: Some(status.into()),
        });
        job
    }

    /// Shell snippet: wait (bounded, about 30 s) until `file` exists, else
    /// fail with exit 9.
    fn wait_for(file: &str) -> String {
        format!(
            "i=0; while [ ! -e {file} ]; do i=$((i+1)); [ $i -gt 600 ] && exit 9; sleep 0.05; done"
        )
    }

    async fn run(root: &Path, plan: &ExecutionPlan, max_parallel: usize) -> RunReport {
        coordinator(root, max_parallel)
            .execute(
                plan,
                &CancellationToken::new(),
                Arc::new(BoundedOutput::new(OutputLimits::default())),
                Arc::new(InMemoryObserver::new()),
            )
            .await
            .expect("run-level checks pass")
    }

    fn status(report: &RunReport, name: &str) -> (JobStatus, Option<SkipReason>) {
        let job = report.job(name).unwrap_or_else(|| panic!("job {name}"));
        (job.status, job.skip_reason)
    }

    #[tokio::test]
    async fn dependent_jobs_start_only_after_their_prerequisites_succeed() {
        let workspace = tempfile::tempdir().unwrap();
        // A sequential stage chains its jobs; `needs` orders jobs inside a
        // parallel stage; the stage barrier orders stages. Each job checks
        // that its prerequisite's marker exists before writing its own.
        let p = plan(vec![
            stage(
                "build",
                false,
                vec![
                    job("compile", &["sleep 0.3", "touch compile.done"]),
                    job("package", &["test -f compile.done", "touch package.done"]),
                ],
            ),
            stage(
                "test",
                true,
                vec![
                    {
                        let mut late = job("late", &["test -f early.done", "touch late.done"]);
                        late.needs = vec!["early".into()];
                        late
                    },
                    job(
                        "early",
                        &["test -f package.done", "sleep 0.3", "touch early.done"],
                    ),
                ],
            ),
        ]);
        assert_eq!(
            p.order()
                .iter()
                .map(|k| p.job(*k).name())
                .collect::<Vec<_>>(),
            ["compile", "package", "early", "late"]
        );
        let report = run(workspace.path(), &p, 4).await;
        for name in ["compile", "package", "early", "late"] {
            assert_eq!(status(&report, name).0, JobStatus::Succeeded, "{name}");
        }
        assert_eq!(report.status, RunStatus::Succeeded);
        assert!(report.verdict.satisfied, "{:?}", report.verdict.reasons);
        assert!(workspace.path().join("late.done").exists());
    }

    #[tokio::test]
    async fn independent_jobs_overlap() {
        let workspace = tempfile::tempdir().unwrap();
        // Each job announces itself and then waits for the other: both can
        // only succeed if they run at the same time.
        let a_wait = wait_for("b.ready");
        let b_wait = wait_for("a.ready");
        let p = plan(vec![stage(
            "pair",
            true,
            vec![
                job("a", &["touch a.ready", &a_wait]),
                job("b", &["touch b.ready", &b_wait]),
            ],
        )]);
        let report = run(workspace.path(), &p, 2).await;
        assert_eq!(status(&report, "a").0, JobStatus::Succeeded);
        assert_eq!(status(&report, "b").0, JobStatus::Succeeded);
    }

    /// Each job puts a marker in `running/`, records how many markers exist,
    /// holds for a moment and removes its marker before exiting. A job's
    /// marker exists only while it runs, so no count can exceed the number
    /// of jobs running at once.
    fn counting_jobs(count: usize) -> Vec<Job> {
        (0..count)
            .map(|i| {
                job(
                    &format!("j{i}"),
                    &[
                        "mkdir -p running counts",
                        "touch running/$FERROUS_JOB; ls running | wc -l > counts/$FERROUS_JOB; \
                         sleep 0.4; rm running/$FERROUS_JOB",
                    ],
                )
            })
            .collect()
    }

    fn counts(root: &Path) -> Vec<usize> {
        let mut counts: Vec<usize> = std::fs::read_dir(root.join("counts"))
            .unwrap()
            .map(|e| {
                std::fs::read_to_string(e.unwrap().path())
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap()
            })
            .collect();
        counts.sort_unstable();
        counts
    }

    #[tokio::test]
    async fn the_concurrency_cap_is_never_exceeded() {
        for cap in [1, 2] {
            let workspace = tempfile::tempdir().unwrap();
            let p = plan(vec![stage("wide", true, counting_jobs(5))]);
            let report = run(workspace.path(), &p, cap).await;
            assert_eq!(report.status, RunStatus::Succeeded, "cap {cap}");
            let counts = counts(workspace.path());
            assert_eq!(counts.len(), 5);
            assert!(
                counts.iter().all(|n| (1..=cap).contains(n)),
                "cap {cap}: observed {counts:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_failed_prerequisite_skips_dependents_while_cleanup_and_independent_work_run() {
        let workspace = tempfile::tempdir().unwrap();
        let p = plan(vec![
            stage(
                "check",
                true,
                vec![
                    job("build", &["echo broken >&2; exit 3"]),
                    job("docs", &["touch docs.ran"]),
                ],
            ),
            stage(
                "after",
                false,
                vec![
                    when_status(job("report", &["touch report.ran"]), "failure"),
                    job("deploy", &["touch deploy.ran"]),
                    when_status(job("cleanup", &["touch cleanup.ran"]), "always"),
                ],
            ),
        ]);
        let report = run(workspace.path(), &p, 4).await;
        assert_eq!(status(&report, "build").0, JobStatus::Failed);
        assert_eq!(
            report.job("build").unwrap().attempts[0].steps[0].exit_code,
            Some(3)
        );
        assert_eq!(status(&report, "docs").0, JobStatus::Succeeded);
        assert_eq!(status(&report, "report").0, JobStatus::Succeeded);
        assert_eq!(
            status(&report, "deploy"),
            (JobStatus::Skipped, Some(SkipReason::DependencyFailed))
        );
        assert_eq!(status(&report, "cleanup").0, JobStatus::Succeeded);
        let root = workspace.path();
        assert!(root.join("docs.ran").exists());
        assert!(root.join("report.ran").exists());
        assert!(root.join("cleanup.ran").exists());
        assert!(
            !root.join("deploy.ran").exists(),
            "a skipped job never spawns"
        );

        assert_eq!(report.status, RunStatus::Failed);
        assert!(!report.verdict.satisfied);
        assert!(report.verdict.reasons.contains(&"job_failed:build".into()));
        assert!(report
            .verdict
            .reasons
            .contains(&"job_skipped:deploy".into()));
    }

    #[tokio::test]
    async fn retries_report_flaky_jobs_and_timeouts_per_attempt() {
        let workspace = tempfile::tempdir().unwrap();
        let mut flaky = job(
            "flaky",
            &["test \"$FERROUS_ATTEMPT\" = 2 || { touch first.failed; exit 1; }"],
        );
        flaky.retry = Some(2);
        let mut slow = job(
            "slow",
            &["echo $FERROUS_ATTEMPT >> slow.attempts; sleep 30"],
        );
        slow.timeout = Some(1);
        slow.retry = Some(1);
        let p = plan(vec![stage("s", true, vec![flaky, slow])]);
        let started = Instant::now();
        let report = run(workspace.path(), &p, 2).await;

        let flaky = report.job("flaky").unwrap();
        assert_eq!(flaky.status, JobStatus::Succeeded);
        assert_eq!(flaky.attempts.len(), 2);
        assert!(flaky.flaky);
        assert_eq!(report.flaky_jobs, ["flaky"]);

        let slow = report.job("slow").unwrap();
        assert_eq!(slow.status, JobStatus::TimedOut);
        assert_eq!(slow.attempts.len(), 2);
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("slow.attempts")).unwrap(),
            "1\n2\n"
        );
        assert!(started.elapsed() < Duration::from_secs(20));
        assert_eq!(report.status, RunStatus::Failed);
    }

    #[tokio::test]
    async fn cancellation_terminates_running_work_and_skips_the_rest() {
        let workspace = tempfile::tempdir().unwrap();
        let p = plan(vec![
            stage(
                "long",
                true,
                vec![
                    job("sleeper", &["touch sleeper.ready; sleep 30", "touch never"]),
                    job("other", &["sleep 30"]),
                ],
            ),
            stage(
                "after",
                false,
                vec![when_status(
                    job("cleanup", &["touch cleanup.ran"]),
                    "always",
                )],
            ),
        ]);
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        let ready = workspace.path().join("sleeper.ready");
        tokio::spawn(async move {
            for _ in 0..600 {
                if ready.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            trigger.cancel();
        });
        let observer = Arc::new(InMemoryObserver::new());
        let started = Instant::now();
        let report = coordinator(workspace.path(), 2)
            .execute(
                &p,
                &cancel,
                Arc::new(BoundedOutput::new(OutputLimits::default())),
                observer.clone(),
            )
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(20));
        assert_eq!(status(&report, "sleeper").0, JobStatus::Cancelled);
        assert_eq!(status(&report, "other").0, JobStatus::Cancelled);
        assert_eq!(
            status(&report, "cleanup"),
            (JobStatus::Skipped, Some(SkipReason::RunCancelled)),
            "no cleanup on cancel"
        );
        assert!(!workspace.path().join("never").exists());
        assert!(!workspace.path().join("cleanup.ran").exists());
        assert_eq!(report.status, RunStatus::Cancelled);
        assert!(!report.verdict.satisfied);

        let events = observer.events();
        assert!(matches!(
            events.last(),
            Some(ExecutionEvent::RunFinished {
                status: RunStatus::Cancelled
            })
        ));
    }

    #[tokio::test]
    async fn a_working_directory_escaping_through_a_link_refuses_the_run() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), workspace.path().join("out")).unwrap();
        let mut escaping = job("escaping", &["true"]);
        escaping.working_directory = Some("out".into());
        let p = plan(vec![stage(
            "s",
            false,
            vec![job("first", &["touch first.ran"]), escaping],
        )]);
        let err = coordinator(workspace.path(), 2)
            .execute(
                &p,
                &CancellationToken::new(),
                Arc::new(BoundedOutput::new(OutputLimits::default())),
                Arc::new(InMemoryObserver::new()),
            )
            .await
            .unwrap_err();
        assert_eq!(
            err,
            PreflightRejection::WorkingDirectoryOutsideWorkspace {
                job: "escaping".into(),
                path: "out".into()
            }
        );
        assert!(
            !workspace.path().join("first.ran").exists(),
            "nothing is spawned when the run is refused"
        );
    }

    #[tokio::test]
    async fn steps_see_the_resolved_environment() {
        let workspace = tempfile::tempdir().unwrap();
        let mut config = pipeline(vec![stage(
            "s",
            false,
            vec![job(
                "env",
                &["printf '%s|%s|%s|%s|%s' \"$CI\" \"$SHARED\" \"$FERROUS_LOCAL\" \"$FERROUS_JOB\" \"$FERROUS_STEP\" > env.txt"],
            )],
        )]);
        config
            .environment
            .insert("SHARED".into(), "pipeline".into());
        config.stages[0].jobs[0]
            .environment
            .insert("SHARED".into(), "job".into());
        let p = ExecutionPlan::build(&config, &PlanOptions::default()).unwrap();
        let report = run(workspace.path(), &p, 1).await;
        assert_eq!(report.status, RunStatus::Succeeded);
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("env.txt")).unwrap(),
            "true|job|true|env|0"
        );
    }
}
