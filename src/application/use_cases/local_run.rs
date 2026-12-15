//! Local run coordinator (spec 08, "Scheduling"; #99).
//!
//! [`LocalRunCoordinator::execute`] drives one [`ExecutionPlan`]: it starts
//! ready jobs in topological order under a concurrency cap, runs each attempt
//! through the domain service [`run_attempt`], retries per the plan, skips
//! jobs per the condition rules, and reports every transition to an
//! [`ExecutionObserver`]. It persists nothing; run state is #100's.
//!
//! There is no fail-fast mode (spec 08, D12): a failure never stops
//! independent work, so one run reports every failure it can find.

use crate::domain::execution::{
    attempt_environment, decide_start, derive_run_status, required_jobs_verdict, run_attempt,
    scheduling::is_ready, should_retry, AttemptRequest, CancellationToken, CommandRunner,
    Diagnostic, ExecutionEvent, ExecutionObserver, ExecutionPlan, JobKey, JobOutcome, JobStatus,
    ObserverError, OutputLimits, OutputSink, PlannedJob, PreflightRejection, RequiredJobsVerdict,
    RunStatus, StartDecision,
};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::task::{Id as TaskId, JoinSet};

/// Settings of one coordinated run.
#[derive(Debug, Clone)]
pub struct CoordinatorSettings {
    /// The workspace root; resolved (canonicalized) by the runner before any
    /// job starts.
    pub workspace_root: PathBuf,
    /// The run ID exposed to steps as `FERROUS_RUN_ID`. The run state leaf
    /// (#100) allocates and persists it; [`CoordinatorSettings::new`] uses a
    /// random UUID.
    pub run_id: String,
    /// The concurrency limit `max_parallel` (spec 08: default is the host's
    /// available parallelism, minimum 1).
    pub max_parallel: NonZeroUsize,
    /// Output bounds per stream.
    pub output_limits: OutputLimits,
}

impl CoordinatorSettings {
    /// Settings for `workspace_root` with a random run ID, the default
    /// concurrency limit and default output limits.
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            run_id: uuid::Uuid::new_v4().to_string(),
            max_parallel: default_max_parallel(),
            output_limits: OutputLimits::default(),
        }
    }

    /// Set the concurrency limit.
    #[must_use]
    pub fn with_max_parallel(mut self, max_parallel: NonZeroUsize) -> Self {
        self.max_parallel = max_parallel;
        self
    }

    /// Set the run ID.
    #[must_use]
    pub fn with_run_id(mut self, run_id: impl Into<String>) -> Self {
        self.run_id = run_id.into();
        self
    }
}

/// The default `max_parallel`: the host's available parallelism, at least 1.
pub fn default_max_parallel() -> NonZeroUsize {
    std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN)
}

/// The in-memory result of a coordinated run, for #100 to map onto its run
/// aggregate and result document.
#[derive(Debug, Clone)]
pub struct RunReport {
    /// The run ID.
    pub run_id: String,
    /// Derived run status.
    pub status: RunStatus,
    /// Every job of the plan, in declaration order.
    pub jobs: Vec<JobOutcome>,
    /// Names of jobs that succeeded only after a retry.
    pub flaky_jobs: Vec<String>,
    /// The plan's warnings.
    pub warnings: Vec<Diagnostic>,
    /// The required-job verdict.
    pub verdict: RequiredJobsVerdict,
    /// The concurrency limit used.
    pub max_parallel: NonZeroUsize,
    /// Why the run ended with status `error`, if it did.
    pub error: Option<String>,
    /// When the coordinator started.
    pub started_at: SystemTime,
    /// Wall-clock duration.
    pub duration: Duration,
}

impl RunReport {
    /// One job's outcome by name.
    pub fn job(&self, name: &str) -> Option<&JobOutcome> {
        self.jobs.iter().find(|j| j.name == name)
    }
}

/// Executes plans over a [`CommandRunner`].
#[derive(Clone)]
pub struct LocalRunCoordinator {
    runner: Arc<dyn CommandRunner>,
    settings: CoordinatorSettings,
}

impl std::fmt::Debug for LocalRunCoordinator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalRunCoordinator")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

/// Forwards events to the observer; the first failure cancels the run.
struct Emitter {
    observer: Arc<dyn ExecutionObserver>,
    run_cancel: CancellationToken,
    error: Mutex<Option<ObserverError>>,
}

impl Emitter {
    async fn emit(&self, event: ExecutionEvent) {
        if let Err(error) = self.observer.on_event(&event).await {
            tracing::error!(%error, "execution observer failed; cancelling the run");
            self.error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_or_insert(error);
            self.run_cancel.cancel();
        }
    }

    fn error(&self) -> Option<ObserverError> {
        self.error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// What a job task needs, shared by all tasks of a run.
struct JobContext {
    runner: Arc<dyn CommandRunner>,
    output: Arc<dyn OutputSink>,
    emitter: Arc<Emitter>,
    cancel: CancellationToken,
    workspace_root: PathBuf,
    run_id: String,
    output_limits: OutputLimits,
    options: crate::domain::execution::ExecutionOptions,
}

impl LocalRunCoordinator {
    /// A coordinator that spawns steps through `runner`.
    pub fn new(runner: Arc<dyn CommandRunner>, settings: CoordinatorSettings) -> Self {
        Self { runner, settings }
    }

    /// The settings.
    pub fn settings(&self) -> &CoordinatorSettings {
        &self.settings
    }

    /// Execute `plan` to completion.
    ///
    /// Before any job starts, the run-level checks run: the runner's
    /// platform, the workspace root, and every selected job's working
    /// directory resolved through symbolic links. A rejection returns `Err`
    /// and nothing is spawned. Afterwards the run always ends with a
    /// [`RunReport`]; a run that executed and failed is not an error.
    ///
    /// `cancel` cancels the run: no further job starts (not even `always`
    /// jobs), running steps are terminated, pending jobs are skipped with
    /// `run_cancelled`. An immediate cancellation skips the grace period.
    ///
    /// # Errors
    ///
    /// A [`PreflightRejection`] from the run-level checks.
    pub async fn execute(
        &self,
        plan: &ExecutionPlan,
        cancel: &CancellationToken,
        output: Arc<dyn OutputSink>,
        observer: Arc<dyn ExecutionObserver>,
    ) -> Result<RunReport, PreflightRejection> {
        let started_at = SystemTime::now();
        let start = Instant::now();
        let workspace_root = self.preflight(plan).await?;

        // The run's own token: the caller's cancellation and an observer
        // failure both cancel it, without the coordinator cancelling the
        // caller's token.
        let run_cancel = CancellationToken::new();
        let emitter = Arc::new(Emitter {
            observer,
            run_cancel: run_cancel.clone(),
            error: Mutex::new(None),
        });
        let context = Arc::new(JobContext {
            runner: Arc::clone(&self.runner),
            output,
            emitter: Arc::clone(&emitter),
            cancel: run_cancel.clone(),
            workspace_root,
            run_id: self.settings.run_id.clone(),
            output_limits: self.settings.output_limits,
            options: plan.execution_options(),
        });

        emitter
            .emit(ExecutionEvent::RunStarted {
                run_id: self.settings.run_id.clone(),
            })
            .await;

        let mut schedule = Schedule {
            plan,
            statuses: vec![JobStatus::Pending; plan.jobs().len()],
            outcomes: vec![None; plan.jobs().len()],
            running: JoinSet::new(),
            tasks: Vec::new(),
            cap: self.settings.max_parallel.get(),
            context: Arc::clone(&context),
        };
        let mut forwarded = false;
        let mut escalated = false;
        loop {
            schedule.start_ready(run_cancel.is_cancelled()).await;
            if schedule.running.is_empty() {
                break;
            }
            tokio::select! {
                joined = schedule.running.join_next_with_id() => {
                    if let Some(joined) = joined {
                        schedule.finish(joined).await;
                    }
                }
                () = cancel.cancelled(), if !forwarded => {
                    forwarded = true;
                    run_cancel.cancel();
                }
                () = cancel.escalated(), if !escalated => {
                    escalated = true;
                    run_cancel.cancel_immediately();
                }
            }
        }

        let jobs = schedule.into_jobs();
        let mut status = derive_run_status(&jobs, emitter.error().is_some());
        emitter.emit(ExecutionEvent::RunFinished { status }).await;
        let error = emitter.error();
        if error.is_some() {
            status = RunStatus::Error;
        }
        let verdict = required_jobs_verdict(plan, &jobs, status);
        Ok(RunReport {
            run_id: self.settings.run_id.clone(),
            status,
            flaky_jobs: jobs
                .iter()
                .filter(|j| j.flaky)
                .map(|j| j.name.clone())
                .collect(),
            jobs,
            warnings: plan.warnings().to_vec(),
            verdict,
            max_parallel: self.settings.max_parallel,
            error: error.map(|e| e.to_string()),
            started_at,
            duration: start.elapsed(),
        })
    }

    /// Run-level checks before anything is spawned; returns the resolved
    /// workspace root.
    async fn preflight(&self, plan: &ExecutionPlan) -> Result<PathBuf, PreflightRejection> {
        self.runner.check_platform()?;
        let root = self
            .runner
            .resolve_working_directory(&self.settings.workspace_root, None)
            .await?;
        for job in plan.jobs().iter().filter(|j| j.is_selected()) {
            if let Some(dir) = job.working_directory() {
                self.runner
                    .resolve_working_directory(&root, Some(dir))
                    .await
                    .map_err(|rejection| with_job(rejection, job.name()))?;
            }
        }
        Ok(root)
    }
}

/// The scheduling state of one run.
struct Schedule<'p> {
    plan: &'p ExecutionPlan,
    statuses: Vec<JobStatus>,
    outcomes: Vec<Option<JobOutcome>>,
    running: JoinSet<JobOutcome>,
    tasks: Vec<(TaskId, JobKey)>,
    cap: usize,
    context: Arc<JobContext>,
}

impl Schedule<'_> {
    /// Start or skip every ready job, in topological order, while slots
    /// remain. A skip can make further jobs ready, so repeat until nothing
    /// changes.
    async fn start_ready(&mut self, cancelled: bool) {
        let plan = self.plan;
        loop {
            let mut changed = false;
            for &key in plan.order() {
                let job = plan.job(key);
                if self.statuses[key.0] != JobStatus::Pending || !is_ready(job, &self.statuses) {
                    continue;
                }
                match decide_start(job, &self.statuses, cancelled) {
                    StartDecision::Skip(reason) => {
                        self.record(JobOutcome::skipped(job, reason)).await;
                        changed = true;
                    }
                    StartDecision::Run if self.running.len() < self.cap => {
                        self.statuses[key.0] = JobStatus::Running;
                        let handle = self
                            .running
                            .spawn(run_job(job.clone(), Arc::clone(&self.context)));
                        self.tasks.push((handle.id(), key));
                        changed = true;
                    }
                    StartDecision::Run => {}
                }
            }
            if !changed {
                break;
            }
        }
    }

    /// Record a finished job task (a panicked task becomes an `error` job).
    async fn finish(&mut self, joined: Result<(TaskId, JobOutcome), tokio::task::JoinError>) {
        let outcome = match joined {
            Ok((id, outcome)) => {
                take_key(&mut self.tasks, id);
                outcome
            }
            Err(error) => {
                let key = take_key(&mut self.tasks, error.id());
                panicked(self.plan.job(key), &error)
            }
        };
        self.record(outcome).await;
    }

    async fn record(&mut self, outcome: JobOutcome) {
        let key = outcome.key;
        self.statuses[key.0] = outcome.status;
        self.context
            .emitter
            .emit(ExecutionEvent::JobFinished {
                outcome: Box::new(outcome.clone()),
            })
            .await;
        self.outcomes[key.0] = Some(outcome);
    }

    /// Every job's outcome, in declaration order.
    fn into_jobs(self) -> Vec<JobOutcome> {
        let plan = self.plan;
        self.outcomes
            .into_iter()
            .enumerate()
            .map(|(k, outcome)| {
                // Once nothing runs every job is terminal: a pending job whose
                // predecessors are terminal is always started or skipped.
                // Guard anyway rather than panic.
                outcome.unwrap_or_else(|| {
                    let job = plan.job(JobKey(k));
                    let mut outcome = JobOutcome::from_attempts(
                        job,
                        Vec::new(),
                        SystemTime::now(),
                        Duration::ZERO,
                    );
                    outcome.started_at = None;
                    outcome.error = Some("the scheduler never reached this job".into());
                    outcome
                })
            })
            .collect()
    }
}

fn with_job(rejection: PreflightRejection, job: &str) -> PreflightRejection {
    match rejection {
        PreflightRejection::WorkingDirectoryOutsideWorkspace { path, .. } => {
            PreflightRejection::WorkingDirectoryOutsideWorkspace {
                job: job.to_string(),
                path,
            }
        }
        other => other,
    }
}

fn take_key(tasks: &mut Vec<(TaskId, JobKey)>, id: TaskId) -> JobKey {
    let index = tasks
        .iter()
        .position(|(task, _)| *task == id)
        .expect("every job task is registered when spawned");
    tasks.swap_remove(index).1
}

fn panicked(job: &PlannedJob, error: &tokio::task::JoinError) -> JobOutcome {
    let mut outcome = JobOutcome::from_attempts(job, Vec::new(), SystemTime::now(), Duration::ZERO);
    outcome.status = JobStatus::Error;
    outcome.error = Some(format!("job task failed: {error}"));
    outcome
}

/// Run every attempt of one job.
async fn run_job(job: PlannedJob, context: Arc<JobContext>) -> JobOutcome {
    let started_at = SystemTime::now();
    let start = Instant::now();
    context
        .emitter
        .emit(ExecutionEvent::JobStarted {
            key: job.key(),
            job: job.name().to_string(),
        })
        .await;
    let mut attempts = Vec::new();
    for attempt in 1..=job.retry().saturating_add(1) {
        context
            .emitter
            .emit(ExecutionEvent::AttemptStarted {
                key: job.key(),
                job: job.name().to_string(),
                attempt,
            })
            .await;
        let request = AttemptRequest {
            job: job.name().to_string(),
            attempt,
            workspace_root: context.workspace_root.clone(),
            working_directory: job.working_directory().map(str::to_string),
            image: job.image().map(str::to_string),
            shell: None,
            commands: job.commands().to_vec(),
            environment: attempt_environment(
                &job,
                &context.run_id,
                attempt,
                &context.workspace_root,
            ),
            timeout: job.timeout(),
            output_limits: context.output_limits,
        };
        let outcome = match run_attempt(
            context.runner.as_ref(),
            &request,
            context.options,
            &context.cancel,
            context.output.as_ref(),
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(rejection) => {
                // The plan and the run-level checks passed, so this is a
                // change on disk since (for example a working directory
                // replaced by a link). Nothing was spawned for the attempt.
                let mut outcome =
                    JobOutcome::from_attempts(&job, attempts, started_at, start.elapsed());
                outcome.status = JobStatus::Error;
                outcome.flaky = false;
                outcome.error = Some(rejection.to_string());
                return outcome;
            }
        };
        context
            .emitter
            .emit(ExecutionEvent::AttemptFinished {
                key: job.key(),
                outcome: outcome.clone(),
            })
            .await;
        let retry = should_retry(&outcome, job.retry(), context.cancel.is_cancelled());
        attempts.push(outcome);
        if !retry {
            break;
        }
    }
    JobOutcome::from_attempts(&job, attempts, started_at, start.elapsed())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::execution::{
        DiscardOutput, InMemoryObserver, PlanOptions, SkipReason, StepOutcome, StepRequest,
        StepStatus, DEFAULT_SHELL,
    };
    use crate::domain::value_objects::pipeline_config::{
        Job, PipelineConfig, Stage, Trigger, WhenCondition,
    };
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A runner that interprets commands without spawning anything:
    /// `ok`, `fail`, `spawn`, `timeout`, `flaky:<n>` (fails the first n
    /// calls), `wait` (sleeps until cancelled).
    #[derive(Default)]
    struct FakeRunner {
        calls: Mutex<Vec<String>>,
        counters: Mutex<HashMap<String, usize>>,
        active: AtomicUsize,
        peak: AtomicUsize,
    }

    #[async_trait]
    impl CommandRunner for FakeRunner {
        fn shell(&self) -> &str {
            DEFAULT_SHELL
        }
        fn check_platform(&self) -> Result<(), PreflightRejection> {
            Ok(())
        }
        async fn resolve_working_directory(
            &self,
            root: &Path,
            relative: Option<&str>,
        ) -> Result<PathBuf, PreflightRejection> {
            if relative == Some("link-out") {
                return Err(PreflightRejection::WorkingDirectoryOutsideWorkspace {
                    job: String::new(),
                    path: "link-out".into(),
                });
            }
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
                .push(format!("{}#{}", request.job(), request.attempt()));
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            let command = request.command();
            let status = if command == "ok" {
                StepStatus::Succeeded
            } else if command == "fail" {
                StepStatus::Failed
            } else if command == "spawn" {
                StepStatus::SpawnFailed
            } else if command == "timeout" {
                StepStatus::TimedOut
            } else if command == "wait" {
                cancel.cancelled().await;
                StepStatus::Cancelled
            } else if let Some(n) = command.strip_prefix("flaky:") {
                let mut counters = self.counters.lock().unwrap();
                let seen = counters.entry(request.job().to_string()).or_default();
                *seen += 1;
                if *seen <= n.parse::<usize>().unwrap() {
                    StepStatus::Failed
                } else {
                    StepStatus::Succeeded
                }
            } else {
                panic!("unknown command {command}")
            };
            self.active.fetch_sub(1, Ordering::SeqCst);
            StepOutcome::not_started(request.index(), command, status)
        }
    }

    fn job(name: &str, command: &str) -> Job {
        let mut job = Job::new(name.into());
        job.add_command(command.into());
        job
    }

    fn with_status(mut job: Job, status: &str) -> Job {
        job.when = Some(WhenCondition {
            branch: None,
            event: None,
            status: Some(status.into()),
        });
        job
    }

    fn parallel(name: &str, jobs: Vec<Job>) -> Stage {
        let mut stage = Stage::new(name.into(), jobs);
        stage.parallel = true;
        stage
    }

    fn plan(stages: Vec<Stage>) -> ExecutionPlan {
        ExecutionPlan::build(
            &PipelineConfig::new(stages, vec![Trigger::Manual]),
            &PlanOptions::default(),
        )
        .unwrap()
    }

    async fn execute(
        runner: Arc<FakeRunner>,
        plan: &ExecutionPlan,
        max_parallel: usize,
        cancel: &CancellationToken,
    ) -> (RunReport, Arc<InMemoryObserver>) {
        let observer = Arc::new(InMemoryObserver::new());
        let coordinator = LocalRunCoordinator::new(
            runner,
            CoordinatorSettings::new("/ws")
                .with_max_parallel(NonZeroUsize::new(max_parallel).unwrap())
                .with_run_id("run-1"),
        );
        let report = coordinator
            .execute(plan, cancel, Arc::new(DiscardOutput), observer.clone())
            .await
            .unwrap();
        (report, observer)
    }

    fn status_of(report: &RunReport, name: &str) -> (JobStatus, Option<SkipReason>) {
        let job = report.job(name).unwrap();
        (job.status, job.skip_reason)
    }

    #[tokio::test]
    async fn the_cap_bounds_concurrency() {
        let runner = Arc::new(FakeRunner::default());
        let jobs = (0..6).map(|i| job(&format!("j{i}"), "ok")).collect();
        let (report, _) = execute(
            runner.clone(),
            &plan(vec![parallel("p", jobs)]),
            2,
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(report.status, RunStatus::Succeeded);
        assert!(report.verdict.satisfied);
        assert_eq!(runner.peak.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn failures_skip_dependents_but_not_independent_work_and_cleanup_runs() {
        let runner = Arc::new(FakeRunner::default());
        let p = plan(vec![
            parallel("check", vec![job("lint", "fail"), job("fmt", "ok")]),
            Stage::new(
                "report".into(),
                vec![
                    with_status(job("on-failure", "ok"), "failure"),
                    job("deploy", "ok"),
                    with_status(job("cleanup", "ok"), "always"),
                ],
            ),
        ]);
        let (report, observer) = execute(runner, &p, 4, &CancellationToken::new()).await;
        assert_eq!(status_of(&report, "lint").0, JobStatus::Failed);
        assert_eq!(status_of(&report, "fmt").0, JobStatus::Succeeded);
        assert_eq!(status_of(&report, "on-failure").0, JobStatus::Succeeded);
        assert_eq!(
            status_of(&report, "deploy"),
            (JobStatus::Skipped, Some(SkipReason::DependencyFailed))
        );
        assert_eq!(status_of(&report, "cleanup").0, JobStatus::Succeeded);
        assert_eq!(report.status, RunStatus::Failed);
        assert!(!report.verdict.satisfied);
        assert!(report.verdict.reasons.contains(&"job_failed:lint".into()));
        let events = observer.events();
        assert!(matches!(
            events.first(),
            Some(ExecutionEvent::RunStarted { .. })
        ));
        assert!(matches!(
            events.last(),
            Some(ExecutionEvent::RunFinished {
                status: RunStatus::Failed
            })
        ));
    }

    #[tokio::test]
    async fn retries_mark_flaky_jobs_and_spawn_failures_are_not_retried() {
        let runner = Arc::new(FakeRunner::default());
        let mut flaky = job("flaky", "flaky:2");
        flaky.retry = Some(2);
        let mut broken = job("broken", "spawn");
        broken.retry = Some(3);
        let mut slow = job("slow", "timeout");
        slow.retry = Some(1);
        let (report, _) = execute(
            runner.clone(),
            &plan(vec![parallel("s", vec![flaky, broken, slow])]),
            4,
            &CancellationToken::new(),
        )
        .await;
        let flaky = report.job("flaky").unwrap();
        assert_eq!(flaky.status, JobStatus::Succeeded);
        assert_eq!(flaky.attempts.len(), 3);
        assert!(flaky.flaky);
        assert_eq!(report.flaky_jobs, ["flaky"]);
        assert_eq!(report.job("broken").unwrap().attempts.len(), 1);
        let slow = report.job("slow").unwrap();
        assert_eq!(slow.status, JobStatus::TimedOut);
        assert_eq!(slow.attempts.len(), 2);
    }

    #[tokio::test]
    async fn cancellation_stops_running_jobs_and_skips_the_rest() {
        let runner = Arc::new(FakeRunner::default());
        let p = plan(vec![
            Stage::new("one".into(), vec![job("wait", "wait")]),
            Stage::new(
                "two".into(),
                vec![with_status(job("cleanup", "ok"), "always")],
            ),
        ]);
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            trigger.cancel();
        });
        let (report, _) = execute(runner, &p, 2, &cancel).await;
        assert_eq!(status_of(&report, "wait").0, JobStatus::Cancelled);
        assert_eq!(
            status_of(&report, "cleanup"),
            (JobStatus::Skipped, Some(SkipReason::RunCancelled))
        );
        assert_eq!(report.status, RunStatus::Cancelled);
    }

    #[tokio::test]
    async fn run_level_rejections_spawn_nothing() {
        let runner = Arc::new(FakeRunner::default());
        let mut escaping = job("b", "ok");
        escaping.working_directory = Some("link-out".into());
        let p = plan(vec![Stage::new("s".into(), vec![job("a", "ok"), escaping])]);
        let coordinator = LocalRunCoordinator::new(runner.clone(), CoordinatorSettings::new("/ws"));
        let err = coordinator
            .execute(
                &p,
                &CancellationToken::new(),
                Arc::new(DiscardOutput),
                Arc::new(InMemoryObserver::new()),
            )
            .await
            .unwrap_err();
        assert_eq!(
            err,
            PreflightRejection::WorkingDirectoryOutsideWorkspace {
                job: "b".into(),
                path: "link-out".into()
            }
        );
        assert_eq!(runner.calls.lock().unwrap().len(), 0, "nothing spawned");
    }

    #[tokio::test]
    async fn an_observer_failure_ends_the_run_with_error() {
        struct Failing;
        #[async_trait]
        impl ExecutionObserver for Failing {
            async fn on_event(&self, event: &ExecutionEvent) -> Result<(), ObserverError> {
                match event {
                    ExecutionEvent::JobFinished { .. } => Err(ObserverError("disk full".into())),
                    _ => Ok(()),
                }
            }
        }
        let runner = Arc::new(FakeRunner::default());
        let p = plan(vec![
            Stage::new("one".into(), vec![job("a", "ok")]),
            Stage::new("two".into(), vec![job("b", "ok")]),
        ]);
        let report = LocalRunCoordinator::new(runner.clone(), CoordinatorSettings::new("/ws"))
            .execute(
                &p,
                &CancellationToken::new(),
                Arc::new(DiscardOutput),
                Arc::new(Failing),
            )
            .await
            .unwrap();
        assert_eq!(report.status, RunStatus::Error);
        assert!(report.error.as_deref().unwrap().contains("disk full"));
        assert_eq!(
            status_of(&report, "b"),
            (JobStatus::Skipped, Some(SkipReason::RunCancelled))
        );
        assert_eq!(*runner.calls.lock().unwrap(), ["a#1"]);
    }
}
