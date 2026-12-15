//! Scheduling rules over an [`ExecutionPlan`] (spec 08, "Conditions",
//! "Scheduling", "Retry and flaky jobs"): when a job may start or must be
//! skipped, whether an attempt is retried, how job and run statuses are
//! derived, and the required-job verdict.
//!
//! The rules are pure functions over plan and status values; the application
//! coordinator drives them and owns concurrency and processes.

use super::attempt::{AttemptOutcome, AttemptStatus};
use super::plan::{ExecutionPlan, JobKey, PlannedJob, RunMode, StatusCondition};
use super::step::StepStatus;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::{Duration, SystemTime};

/// Job status (spec 08, "Lifecycle"). `Interrupted` belongs to recovery
/// (#100, the run aggregate) and is never produced by the scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    /// Waiting for predecessors.
    Pending,
    /// An attempt is executing.
    Running,
    /// Every step of the last attempt exited 0.
    Succeeded,
    /// A step exited non-zero, was killed by a signal, or could not be spawned.
    Failed,
    /// The last attempt exceeded the job timeout.
    TimedOut,
    /// Stopped because the run was cancelled.
    Cancelled,
    /// Never started; see [`SkipReason`].
    Skipped,
    /// Refused by policy before spawning (#101).
    Blocked,
    /// Ferrous failed around the job.
    Error,
    /// Was running when the owning process disappeared (recovery only).
    Interrupted,
}

impl JobStatus {
    /// Whether the status is final.
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending | Self::Running)
    }

    /// Whether the status makes the upstream outcome of every descendant
    /// `failure` (and the run `failed`): `failed`, `timed_out` or `error`.
    pub fn is_failure(self) -> bool {
        matches!(self, Self::Failed | Self::TimedOut | Self::Error)
    }

    /// The job status an attempt status maps to.
    pub fn of_attempt(status: AttemptStatus) -> Self {
        match status {
            AttemptStatus::Succeeded => Self::Succeeded,
            AttemptStatus::Failed => Self::Failed,
            AttemptStatus::TimedOut => Self::TimedOut,
            AttemptStatus::Cancelled => Self::Cancelled,
            AttemptStatus::Error => Self::Error,
        }
    }

    /// The stable `snake_case` name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
            Self::Skipped => "skipped",
            Self::Blocked => "blocked",
            Self::Error => "error",
            Self::Interrupted => "interrupted",
        }
    }
}

impl fmt::Display for JobStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a job was skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// A `branch`, `event` or `status: failure` condition is false.
    ConditionFalse,
    /// A transitive predecessor failed and the job runs only on success.
    DependencyFailed,
    /// A transitive predecessor was blocked by policy.
    DependencyBlocked,
    /// Left out by a job selection.
    NotSelected,
    /// The run was cancelled before the job started.
    RunCancelled,
}

impl SkipReason {
    /// The stable `snake_case` name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ConditionFalse => "condition_false",
            Self::DependencyFailed => "dependency_failed",
            Self::DependencyBlocked => "dependency_blocked",
            Self::NotSelected => "not_selected",
            Self::RunCancelled => "run_cancelled",
        }
    }
}

/// The upstream outcome of a job: `failure` if any transitive predecessor
/// ended `failed`, `timed_out` or `error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamOutcome {
    /// No transitive predecessor failed.
    Success,
    /// At least one transitive predecessor failed.
    Failure,
}

/// Whether a ready job starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartDecision {
    /// Start the job.
    Run,
    /// Skip it with this reason.
    Skip(SkipReason),
}

/// The upstream outcome of `job` given the current statuses (indexed by
/// [`JobKey`]).
pub fn upstream_outcome(job: &PlannedJob, statuses: &[JobStatus]) -> UpstreamOutcome {
    if job.ancestors().iter().any(|k| statuses[k.0].is_failure()) {
        UpstreamOutcome::Failure
    } else {
        UpstreamOutcome::Success
    }
}

/// Whether every predecessor of `job` is terminal.
pub fn is_ready(job: &PlannedJob, statuses: &[JobStatus]) -> bool {
    job.predecessors()
        .iter()
        .all(|k| statuses[k.0].is_terminal())
}

/// Decide whether a ready job starts (spec 08, "Conditions"), in this order:
///
/// 1. not selected → `not_selected`;
/// 2. the run was cancelled → `run_cancelled` (no cleanup-on-cancel);
/// 3. a `branch` or `event` condition is false → `condition_false`;
/// 4. a transitive predecessor is `blocked` → `dependency_blocked`;
/// 5. every status condition must accept the upstream outcome: `success`
///    rejects a failure (`dependency_failed`), `failure` rejects a success
///    (`condition_false`), `always` accepts both.
pub fn decide_start(job: &PlannedJob, statuses: &[JobStatus], cancelled: bool) -> StartDecision {
    if !job.is_selected() {
        return StartDecision::Skip(SkipReason::NotSelected);
    }
    if cancelled {
        return StartDecision::Skip(SkipReason::RunCancelled);
    }
    if !job.condition_holds() {
        return StartDecision::Skip(SkipReason::ConditionFalse);
    }
    if job
        .ancestors()
        .iter()
        .any(|k| statuses[k.0] == JobStatus::Blocked)
    {
        return StartDecision::Skip(SkipReason::DependencyBlocked);
    }
    let upstream = upstream_outcome(job, statuses);
    for status in job.condition().effective_statuses() {
        match (status, upstream) {
            (StatusCondition::Success, UpstreamOutcome::Failure) => {
                return StartDecision::Skip(SkipReason::DependencyFailed)
            }
            (StatusCondition::Failure, UpstreamOutcome::Success) => {
                return StartDecision::Skip(SkipReason::ConditionFalse)
            }
            _ => {}
        }
    }
    StartDecision::Run
}

/// Whether a finished attempt is run again (spec 08, "Retry and flaky
/// jobs"): only `failed` or `timed_out` attempts, while attempts remain and
/// the run is not cancelled. A spawn failure is never retried, and neither is
/// `error`: when a step both timed out and lost output, the attempt is
/// `error` (output loss wins, see [`run_attempt`](super::attempt::run_attempt))
/// and is not retried.
pub fn should_retry(outcome: &AttemptOutcome, retry: u32, cancelled: bool) -> bool {
    if cancelled || outcome.attempt > retry {
        return false;
    }
    match outcome.status {
        AttemptStatus::TimedOut => true,
        AttemptStatus::Failed => outcome
            .first_unsuccessful_step()
            .is_none_or(|step| step.status != StepStatus::SpawnFailed),
        AttemptStatus::Succeeded | AttemptStatus::Cancelled | AttemptStatus::Error => false,
    }
}

/// The environment of one attempt of `job`, in precedence order (spec 08,
/// "Environment"): Ferrous defaults (`CI=true`), the declared pipeline and job
/// environment, then the reserved variables. Level 1 (the inherited host
/// environment) is the process's own; level 5 (secrets) is #101's;
/// `FERROUS_STEP` is appended per step by
/// [`run_attempt`](super::attempt::run_attempt).
pub fn attempt_environment(
    job: &PlannedJob,
    run_id: &str,
    attempt: u32,
    workspace_root: &std::path::Path,
) -> Vec<(String, String)> {
    let mut env = Vec::with_capacity(job.environment().len() + 6);
    env.push(("CI".to_string(), "true".to_string()));
    env.extend_from_slice(job.environment());
    env.push(("FERROUS_LOCAL".to_string(), "true".to_string()));
    env.push(("FERROUS_RUN_ID".to_string(), run_id.to_string()));
    env.push(("FERROUS_JOB".to_string(), job.name().to_string()));
    env.push(("FERROUS_ATTEMPT".to_string(), attempt.to_string()));
    env.push((
        "FERROUS_WORKSPACE".to_string(),
        workspace_root.display().to_string(),
    ));
    env
}

/// What happened to one job of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobOutcome {
    /// Plan key.
    pub key: JobKey,
    /// Job name.
    pub name: String,
    /// Stage name.
    pub stage: String,
    /// Terminal status.
    pub status: JobStatus,
    /// Set when `status` is [`JobStatus::Skipped`].
    pub skip_reason: Option<SkipReason>,
    /// Set when `status` is [`JobStatus::Blocked`] (#101).
    pub block_reason: Option<String>,
    /// Every attempt, in order.
    pub attempts: Vec<AttemptOutcome>,
    /// Succeeded after at least one attempt that did not.
    pub flaky: bool,
    /// Why Ferrous failed around the job (see [`JobOutcome::errored`]), for
    /// example a preflight rejection at spawn time; that refused attempt is
    /// recorded with status `error` and every step `not_run`.
    pub error: Option<String>,
    /// When the job started, if it did.
    pub started_at: Option<SystemTime>,
    /// Wall-clock duration from the first attempt's start.
    pub duration: Duration,
}

impl JobOutcome {
    /// A job that never started.
    pub fn skipped(job: &PlannedJob, reason: SkipReason) -> Self {
        Self {
            key: job.key(),
            name: job.name().to_string(),
            stage: job.stage().to_string(),
            status: JobStatus::Skipped,
            skip_reason: Some(reason),
            block_reason: None,
            attempts: Vec::new(),
            flaky: false,
            error: None,
            started_at: None,
            duration: Duration::ZERO,
        }
    }

    /// The outcome of a job from its attempts: the last attempt's status,
    /// flaky when it succeeded after an unsuccessful attempt.
    pub fn from_attempts(
        job: &PlannedJob,
        attempts: Vec<AttemptOutcome>,
        started_at: SystemTime,
        duration: Duration,
    ) -> Self {
        let status = attempts
            .last()
            .map_or(JobStatus::Error, |a| JobStatus::of_attempt(a.status));
        let flaky = status == JobStatus::Succeeded && attempts.len() > 1;
        Self {
            key: job.key(),
            name: job.name().to_string(),
            stage: job.stage().to_string(),
            status,
            skip_reason: None,
            block_reason: None,
            attempts,
            flaky,
            error: None,
            started_at: Some(started_at),
            duration,
        }
    }

    /// A job Ferrous failed around (status `error`, never flaky), with the
    /// attempts it made before: for example an attempt refused at spawn time
    /// or a job task that panicked. `error` says why.
    pub fn errored(
        job: &PlannedJob,
        attempts: Vec<AttemptOutcome>,
        error: impl Into<String>,
        started_at: Option<SystemTime>,
        duration: Duration,
    ) -> Self {
        Self {
            key: job.key(),
            name: job.name().to_string(),
            stage: job.stage().to_string(),
            status: JobStatus::Error,
            skip_reason: None,
            block_reason: None,
            attempts,
            flaky: false,
            error: Some(error.into()),
            started_at,
            duration,
        }
    }
}

/// Terminal status of an executed run (spec 08, "Lifecycle"). `queued`,
/// `running` and `interrupted` belong to the run aggregate (#100).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// No job failed, timed out, was cancelled or errored.
    Succeeded,
    /// At least one job failed, timed out or errored.
    Failed,
    /// Cancellation took effect before the run finished otherwise.
    Cancelled,
    /// Ferrous itself could not continue (for example the observer failed).
    Error,
}

impl RunStatus {
    /// The stable `snake_case` name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Error => "error",
        }
    }
}

/// Derive the run status with the contract's precedence: `error`,
/// `cancelled`, `failed`, `succeeded`. Cancellation took effect when a job
/// was cancelled or skipped with `run_cancelled`.
pub fn derive_run_status(jobs: &[JobOutcome], ferrous_error: bool) -> RunStatus {
    if ferrous_error {
        RunStatus::Error
    } else if jobs.iter().any(|j| {
        j.status == JobStatus::Cancelled || j.skip_reason == Some(SkipReason::RunCancelled)
    }) {
        RunStatus::Cancelled
    } else if jobs.iter().any(|j| j.status.is_failure()) {
        RunStatus::Failed
    } else {
        RunStatus::Succeeded
    }
}

/// Whether the jobs a run had to execute all succeeded (the part of the
/// commit-readiness rule that depends only on the run; #103 adds source and
/// definition freshness).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequiredJobsVerdict {
    /// True only when `reasons` is empty.
    pub satisfied: bool,
    /// Stable reason codes (spec 08, "Commit readiness"): `run_status:<s>`,
    /// `job_failed:<job>`, `partial`, `job_skipped:<job>`, `job_blocked:<job>`.
    pub reasons: Vec<String>,
}

/// The required-job verdict. Every job whose conditions evaluate true is
/// required; a failed prerequisite therefore always leaves a reason (the
/// failed job itself, and every dependent skipped with `dependency_failed`).
pub fn required_jobs_verdict(
    plan: &ExecutionPlan,
    jobs: &[JobOutcome],
    status: RunStatus,
) -> RequiredJobsVerdict {
    let mut reasons = Vec::new();
    if status != RunStatus::Succeeded {
        reasons.push(format!("run_status:{}", status.as_str()));
    }
    for job in jobs.iter().filter(|j| j.status.is_failure()) {
        reasons.push(format!("job_failed:{}", job.name));
    }
    if plan.is_partial() {
        reasons.push("partial".to_string());
    }
    for job in jobs {
        if matches!(
            job.skip_reason,
            Some(SkipReason::DependencyFailed | SkipReason::RunCancelled)
        ) || job.status == JobStatus::Cancelled
        {
            reasons.push(format!("job_skipped:{}", job.name));
        }
        let exempt = plan.options().mode == RunMode::Validate
            && job.block_reason.as_deref() == Some("side_effects_disabled");
        if job.status == JobStatus::Blocked && !exempt {
            reasons.push(format!("job_blocked:{}", job.name));
        }
    }
    RequiredJobsVerdict {
        satisfied: reasons.is_empty(),
        reasons,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::execution::plan::PlanOptions;
    use crate::domain::execution::step::StepOutcome;
    use crate::domain::value_objects::pipeline_config::{
        Job, PipelineConfig, Stage, Trigger, WhenCondition,
    };

    fn job(name: &str, status: Option<&str>) -> Job {
        let mut job = Job::new(name.into());
        job.add_command("true".into());
        job.when = status.map(|s| WhenCondition {
            branch: None,
            event: None,
            status: Some(s.into()),
        });
        job
    }

    /// build → report (failure) → deploy (success) → cleanup (always), each
    /// in its own stage.
    fn plan() -> ExecutionPlan {
        let stages = [
            job("build", None),
            job("report", Some("failure")),
            job("deploy", None),
            job("cleanup", Some("always")),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, j)| Stage::new(format!("s{i}"), vec![j]))
        .collect();
        ExecutionPlan::build(
            &PipelineConfig::new(stages, vec![Trigger::Manual]),
            &PlanOptions::default(),
        )
        .unwrap()
    }

    fn decide(plan: &ExecutionPlan, k: usize, statuses: &[JobStatus]) -> StartDecision {
        decide_start(plan.job(JobKey(k)), statuses, false)
    }

    #[test]
    fn a_failure_stays_visible_past_a_failure_only_stage() {
        use JobStatus::*;
        let plan = plan();
        let st = [Failed, Pending, Pending, Pending];
        assert_eq!(decide(&plan, 1, &st), StartDecision::Run);
        let st = [Failed, Succeeded, Pending, Pending];
        assert_eq!(
            decide(&plan, 2, &st),
            StartDecision::Skip(SkipReason::DependencyFailed)
        );
        let st = [Failed, Succeeded, Skipped, Pending];
        assert_eq!(decide(&plan, 3, &st), StartDecision::Run, "always cleanup");
    }

    #[test]
    fn on_success_failure_jobs_are_condition_false() {
        use JobStatus::*;
        let plan = plan();
        assert_eq!(
            decide(&plan, 1, &[Succeeded, Pending, Pending, Pending]),
            StartDecision::Skip(SkipReason::ConditionFalse)
        );
        assert_eq!(
            decide(&plan, 2, &[Succeeded, Skipped, Pending, Pending]),
            StartDecision::Run,
            "a skipped (condition_false) job is not a failure"
        );
    }

    #[test]
    fn timeouts_and_errors_are_failures_and_blocked_ancestors_block() {
        use JobStatus::*;
        let plan = plan();
        for failed in [TimedOut, Error] {
            assert_eq!(
                upstream_outcome(plan.job(JobKey(2)), &[failed, Succeeded, Pending, Pending]),
                UpstreamOutcome::Failure
            );
        }
        assert_eq!(
            decide(&plan, 3, &[Blocked, Skipped, Skipped, Pending]),
            StartDecision::Skip(SkipReason::DependencyBlocked)
        );
    }

    #[test]
    fn cancellation_skips_even_always_jobs() {
        use JobStatus::*;
        let plan = plan();
        assert_eq!(
            decide_start(
                plan.job(JobKey(3)),
                &[Cancelled, Skipped, Skipped, Pending],
                true
            ),
            StartDecision::Skip(SkipReason::RunCancelled)
        );
    }

    fn attempt(n: u32, status: AttemptStatus, step: StepStatus) -> AttemptOutcome {
        AttemptOutcome {
            job: "j".into(),
            attempt: n,
            status,
            steps: vec![StepOutcome::not_started(0, "x", step)],
            started_at: SystemTime::now(),
            duration: Duration::ZERO,
        }
    }

    #[test]
    fn retry_rules() {
        let failed = attempt(1, AttemptStatus::Failed, StepStatus::Failed);
        assert!(should_retry(&failed, 1, false));
        assert!(!should_retry(&failed, 0, false), "no retry configured");
        assert!(!should_retry(&failed, 1, true), "cancelled");
        let last = attempt(2, AttemptStatus::Failed, StepStatus::Failed);
        assert!(!should_retry(&last, 1, false), "attempts exhausted");
        assert!(should_retry(
            &attempt(1, AttemptStatus::TimedOut, StepStatus::TimedOut),
            3,
            false
        ));
        assert!(!should_retry(
            &attempt(1, AttemptStatus::Failed, StepStatus::SpawnFailed),
            3,
            false
        ));
        // A timed-out step whose output was lost: the attempt is `error`
        // (output loss wins) and is not retried.
        assert!(!should_retry(
            &attempt(1, AttemptStatus::Error, StepStatus::TimedOut),
            3,
            false
        ));
        assert!(!should_retry(
            &attempt(1, AttemptStatus::Cancelled, StepStatus::Cancelled),
            3,
            false
        ));
    }

    #[test]
    fn flaky_and_run_status_and_verdict() {
        let plan = plan();
        let build = plan.job(JobKey(0));
        let ok = JobOutcome::from_attempts(
            build,
            vec![
                attempt(1, AttemptStatus::Failed, StepStatus::Failed),
                attempt(2, AttemptStatus::Succeeded, StepStatus::Succeeded),
            ],
            SystemTime::now(),
            Duration::ZERO,
        );
        assert_eq!(ok.status, JobStatus::Succeeded);
        assert!(ok.flaky);

        let skipped = |k: usize, r| JobOutcome::skipped(plan.job(JobKey(k)), r);
        let jobs = vec![
            ok.clone(),
            skipped(1, SkipReason::ConditionFalse),
            JobOutcome::from_attempts(
                plan.job(JobKey(2)),
                vec![attempt(1, AttemptStatus::Succeeded, StepStatus::Succeeded)],
                SystemTime::now(),
                Duration::ZERO,
            ),
        ];
        assert_eq!(derive_run_status(&jobs, false), RunStatus::Succeeded);
        let verdict = required_jobs_verdict(&plan, &jobs, RunStatus::Succeeded);
        assert!(verdict.satisfied, "{:?}", verdict.reasons);

        let failed = JobOutcome::from_attempts(
            build,
            vec![attempt(1, AttemptStatus::Failed, StepStatus::Failed)],
            SystemTime::now(),
            Duration::ZERO,
        );
        let jobs = vec![
            failed,
            JobOutcome::from_attempts(
                plan.job(JobKey(1)),
                vec![attempt(1, AttemptStatus::Succeeded, StepStatus::Succeeded)],
                SystemTime::now(),
                Duration::ZERO,
            ),
            skipped(2, SkipReason::DependencyFailed),
        ];
        let status = derive_run_status(&jobs, false);
        assert_eq!(status, RunStatus::Failed);
        let verdict = required_jobs_verdict(&plan, &jobs, status);
        assert!(!verdict.satisfied);
        assert_eq!(
            verdict.reasons,
            [
                "run_status:failed",
                "job_failed:build",
                "job_skipped:deploy"
            ]
        );

        let jobs = vec![skipped(0, SkipReason::RunCancelled)];
        assert_eq!(derive_run_status(&jobs, false), RunStatus::Cancelled);
        assert_eq!(derive_run_status(&jobs, true), RunStatus::Error);
    }
}
