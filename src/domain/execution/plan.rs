//! The execution plan: the only input the scheduler accepts (spec 08,
//! "Execution plan", D1, D2, D4–D7).
//!
//! [`ExecutionPlan::build`] is the plan's only constructor. It validates the
//! IR, applies the local-execution rules of the supported subset, collects
//! **every** diagnostic and returns a plan only when none of them is an error,
//! so unvalidated or unsupported definitions cannot reach a runner.

use super::diagnostic::{pointer_token, Diagnostic, DiagnosticKind, PlanRejected};
use super::preflight::{
    check_command, check_environment_entry, check_image, check_working_directory, ExecutionOptions,
    PreflightRejection,
};
use crate::domain::value_objects::pipeline_config::{
    Job, PipelineConfig, Stage, WhenCondition, DEFAULT_VERSION,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::time::Duration;

/// Default per-attempt job timeout when `timeout` is not set (seconds).
pub const DEFAULT_JOB_TIMEOUT_SECS: u64 = 3600;

/// Highest accepted `retry` value.
pub const MAX_RETRY: u32 = 3;

/// Prefix of the reserved environment variables a definition cannot set.
pub const RESERVED_ENV_PREFIX: &str = "FERROUS_";

/// A job's stable key within a plan: its index in declaration order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JobKey(pub usize);

impl fmt::Display for JobKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// The event a run evaluates `when.event` against, spelled like the IR's
/// `Trigger` `type` values (D4). A local run is always [`RunEvent::Manual`]
/// (D3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum RunEvent {
    /// A push.
    Push,
    /// A pull request.
    PullRequest,
    /// A tag.
    Tag,
    /// A schedule.
    Schedule,
    /// A manual start; every local run.
    #[default]
    Manual,
}

impl RunEvent {
    /// Parse the case-sensitive `Trigger` spelling.
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "Push" => Self::Push,
            "PullRequest" => Self::PullRequest,
            "Tag" => Self::Tag,
            "Schedule" => Self::Schedule,
            "Manual" => Self::Manual,
            _ => return None,
        })
    }
}

/// Run mode (spec 08, "Execution policy"). The mode only reaches policy
/// (#101); the plan carries it so that it is part of the graph identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunMode {
    /// The default: no side effects.
    #[default]
    Validate,
    /// Deploy, with an authorization record (#101).
    Deploy,
}

/// What the caller asks of a plan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanOptions {
    /// The run's event; [`RunEvent::Manual`] for a local run.
    pub event: RunEvent,
    /// The workspace's current branch, when known.
    pub branch: Option<String>,
    /// Jobs to run; empty means all. Their transitive predecessors are added.
    pub select: Vec<String>,
    /// Run jobs that declare an `image` on the host (`--ignore-image`).
    pub ignore_image: bool,
    /// Run mode.
    pub mode: RunMode,
}

/// `when.status` values (D4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusCondition {
    /// Run when no transitive predecessor failed (the default).
    Success,
    /// Run only when a transitive predecessor failed.
    Failure,
    /// Run either way (cleanup).
    Always,
}

impl StatusCondition {
    /// Parse the IR spelling.
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "success" => Self::Success,
            "failure" => Self::Failure,
            "always" => Self::Always,
            _ => return None,
        })
    }
}

/// A job's combined condition: the stage's `when` and the job's own, all of
/// which must hold (logical AND).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobCondition {
    /// Branch globs (`*`, `?`), stage first.
    pub branches: Vec<String>,
    /// Required events, stage first.
    pub events: Vec<RunEvent>,
    /// Status conditions, stage first. Empty means `success`.
    pub statuses: Vec<StatusCondition>,
}

impl JobCondition {
    /// Whether the branch and event parts hold for a run with `event` on
    /// `branch`. With no branch known, any branch condition is false.
    pub fn branch_and_event_hold(&self, event: RunEvent, branch: Option<&str>) -> bool {
        self.events.iter().all(|e| *e == event)
            && self
                .branches
                .iter()
                .all(|pattern| branch.is_some_and(|b| glob_match(pattern, b)))
    }

    /// The effective status conditions: `[success]` when none is declared.
    pub fn effective_statuses(&self) -> &[StatusCondition] {
        if self.statuses.is_empty() {
            &[StatusCondition::Success]
        } else {
            &self.statuses
        }
    }
}

/// One job of the plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlannedJob {
    key: JobKey,
    name: String,
    stage: String,
    commands: Vec<String>,
    #[serde(with = "duration_secs")]
    timeout: Duration,
    retry: u32,
    working_directory: Option<String>,
    environment: Vec<(String, String)>,
    image: Option<String>,
    condition: JobCondition,
    condition_holds: bool,
    predecessors: BTreeSet<JobKey>,
    ancestors: BTreeSet<JobKey>,
    selected: bool,
}

impl PlannedJob {
    /// Stable key (declaration index).
    pub fn key(&self) -> JobKey {
        self.key
    }
    /// Job name (unique pipeline-wide).
    pub fn name(&self) -> &str {
        &self.name
    }
    /// Name of the job's stage.
    pub fn stage(&self) -> &str {
        &self.stage
    }
    /// The commands, one step each.
    pub fn commands(&self) -> &[String] {
        &self.commands
    }
    /// Resolved per-attempt timeout.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }
    /// How many more attempts a failed or timed-out attempt gets.
    pub fn retry(&self) -> u32 {
        self.retry
    }
    /// `working_directory`, relative to the workspace root.
    pub fn working_directory(&self) -> Option<&str> {
        self.working_directory.as_deref()
    }
    /// Declared environment, pipeline level then job level (later wins).
    pub fn environment(&self) -> &[(String, String)] {
        &self.environment
    }
    /// The declared image (only present when `ignore_image` was given).
    pub fn image(&self) -> Option<&str> {
        self.image.as_deref()
    }
    /// The job's combined condition.
    pub fn condition(&self) -> &JobCondition {
        &self.condition
    }
    /// Whether the branch and event conditions hold for this plan's options.
    pub fn condition_holds(&self) -> bool {
        self.condition_holds
    }
    /// Direct predecessors: stage barrier, sequential chaining and `needs`.
    pub fn predecessors(&self) -> &BTreeSet<JobKey> {
        &self.predecessors
    }
    /// Transitive predecessors.
    pub fn ancestors(&self) -> &BTreeSet<JobKey> {
        &self.ancestors
    }
    /// Whether the job is part of the selection (always true without one).
    pub fn is_selected(&self) -> bool {
        self.selected
    }
}

/// A validated, executable plan. Built only by [`ExecutionPlan::build`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExecutionPlan {
    jobs: Vec<PlannedJob>,
    order: Vec<JobKey>,
    options: PlanOptions,
    warnings: Vec<Diagnostic>,
}

impl ExecutionPlan {
    /// Validate `config` against the local-execution rules and build a plan.
    ///
    /// # Errors
    ///
    /// [`PlanRejected`] with every diagnostic found (errors and warnings) when
    /// at least one is an error. Nothing is spawned in either case.
    pub fn build(config: &PipelineConfig, options: &PlanOptions) -> Result<Self, PlanRejected> {
        let mut diagnostics = Vec::new();
        let ir_valid = match config.validate() {
            Ok(()) => true,
            Err(error) => {
                diagnostics.push(Diagnostic::error(
                    DiagnosticKind::IrInvalid,
                    error.to_string(),
                ));
                false
            }
        };
        check_pipeline(config, options, &mut diagnostics);
        let select = check_selection(config, options, &mut diagnostics);

        if diagnostics.iter().any(Diagnostic::is_error) || !ir_valid {
            return Err(PlanRejected { diagnostics });
        }

        let jobs = plan_jobs(config, options);
        let Some(order) = topological_order(&jobs) else {
            // Unreachable after `validate` and the forward-`needs` rule; kept
            // so that a gap in either is a diagnostic, not a hang.
            diagnostics.push(Diagnostic::error(
                DiagnosticKind::IrInvalid,
                "the job dependencies form a cycle",
            ));
            return Err(PlanRejected { diagnostics });
        };
        let mut plan = Self {
            jobs,
            order,
            options: options.clone(),
            warnings: diagnostics,
        };
        plan.compute_ancestors();
        plan.apply_selection(&select);
        Ok(plan)
    }

    /// Every job, in declaration order (`jobs()[k.0]` is job `k`).
    pub fn jobs(&self) -> &[PlannedJob] {
        &self.jobs
    }

    /// One job by key.
    pub fn job(&self, key: JobKey) -> &PlannedJob {
        &self.jobs[key.0]
    }

    /// One job by name.
    pub fn job_by_name(&self, name: &str) -> Option<&PlannedJob> {
        self.jobs.iter().find(|j| j.name == name)
    }

    /// The deterministic topological order (Kahn's algorithm, earliest
    /// declared ready job first).
    pub fn order(&self) -> &[JobKey] {
        &self.order
    }

    /// The options the plan was built with.
    pub fn options(&self) -> &PlanOptions {
        &self.options
    }

    /// Warnings to copy into the run result.
    pub fn warnings(&self) -> &[Diagnostic] {
        &self.warnings
    }

    /// The opt-ins that [`run_attempt`](super::attempt::run_attempt) needs.
    pub fn execution_options(&self) -> ExecutionOptions {
        ExecutionOptions {
            ignore_image: self.options.ignore_image,
        }
    }

    /// Whether a selection left some jobs out (a partial run).
    pub fn is_partial(&self) -> bool {
        self.jobs.iter().any(|j| !j.selected)
    }

    /// `plan.graph_digest` (spec 08, "Definition and graph identity"):
    /// `sha256:` of the canonical JSON of the full plan before job selection.
    ///
    /// It covers every job (key, name, stage, commands, resolved timeout,
    /// retry, working directory, declared environment, image, condition and
    /// predecessor set), the topological order, and the options that change
    /// what a job does or whether it runs (event, branch, `ignore_image`,
    /// mode). It excludes the selection, `max_parallel` and reuse, so a
    /// selected run or a rerun of the same definition has the digest of the
    /// full run. The JSON is canonical because every field is serialized in
    /// a fixed order from ordered collections.
    pub fn graph_digest(&self) -> String {
        #[derive(Serialize)]
        struct GraphJob<'a> {
            key: JobKey,
            name: &'a str,
            stage: &'a str,
            commands: &'a [String],
            timeout_secs: u64,
            retry: u32,
            working_directory: Option<&'a str>,
            environment: &'a [(String, String)],
            image: Option<&'a str>,
            condition: &'a JobCondition,
            predecessors: &'a BTreeSet<JobKey>,
        }
        #[derive(Serialize)]
        struct GraphOptions<'a> {
            event: RunEvent,
            branch: Option<&'a str>,
            ignore_image: bool,
            mode: RunMode,
        }
        #[derive(Serialize)]
        struct Graph<'a> {
            jobs: Vec<GraphJob<'a>>,
            order: &'a [JobKey],
            options: GraphOptions<'a>,
        }
        let graph = Graph {
            jobs: self
                .jobs
                .iter()
                .map(|job| GraphJob {
                    key: job.key,
                    name: &job.name,
                    stage: &job.stage,
                    commands: &job.commands,
                    timeout_secs: job.timeout.as_secs(),
                    retry: job.retry,
                    working_directory: job.working_directory.as_deref(),
                    environment: &job.environment,
                    image: job.image.as_deref(),
                    condition: &job.condition,
                    predecessors: &job.predecessors,
                })
                .collect(),
            order: &self.order,
            options: GraphOptions {
                event: self.options.event,
                branch: self.options.branch.as_deref(),
                ignore_image: self.options.ignore_image,
                mode: self.options.mode,
            },
        };
        // Serializing these plain structs cannot fail.
        let json = serde_json::to_vec(&graph).unwrap_or_default();
        super::identity::sha256_digest(&json)
    }

    fn compute_ancestors(&mut self) {
        for &key in &self.order.clone() {
            let mut ancestors = BTreeSet::new();
            for &pred in &self.jobs[key.0].predecessors {
                ancestors.insert(pred);
                ancestors.extend(self.jobs[pred.0].ancestors.iter().copied());
            }
            self.jobs[key.0].ancestors = ancestors;
        }
    }

    fn apply_selection(&mut self, select: &[JobKey]) {
        if select.is_empty() {
            return;
        }
        let mut selected: BTreeSet<JobKey> = select.iter().copied().collect();
        for key in select {
            selected.extend(self.jobs[key.0].ancestors.iter().copied());
        }
        for job in &mut self.jobs {
            job.selected = selected.contains(&job.key);
        }
    }
}

mod duration_secs {
    use serde::Serializer;
    use std::time::Duration;

    pub fn serialize<S: Serializer>(value: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(value.as_secs())
    }
}

fn stage_path(stage: usize) -> String {
    format!("/stages/{stage}")
}

fn job_path(stage: usize, job: usize) -> String {
    format!("/stages/{stage}/jobs/{job}")
}

fn check_pipeline(config: &PipelineConfig, options: &PlanOptions, out: &mut Vec<Diagnostic>) {
    if config.version != DEFAULT_VERSION {
        out.push(
            Diagnostic::error(
                DiagnosticKind::UnsupportedVersion,
                format!(
                    "pipeline version '{}' is not supported; use '{DEFAULT_VERSION}'",
                    config.version
                ),
            )
            .at("/version"),
        );
    }
    if config.notifications.is_some() {
        out.push(
            Diagnostic::warning(
                DiagnosticKind::IgnoredField,
                "notifications are never sent from a local run",
            )
            .at("/notifications"),
        );
    }
    for (name, value) in &config.environment {
        if let Some(d) = check_env(name, value, "") {
            out.push(d.at(format!("/environment/{}", pointer_token(name))));
        }
    }
    for (s, stage) in config.stages.iter().enumerate() {
        if let Some(when) = &stage.when {
            check_when(when, &stage_path(s), &stage.name, None, out);
        }
        for (j, job) in stage.jobs.iter().enumerate() {
            check_job(stage, s, job, j, options, out);
        }
    }
}

fn check_when(
    when: &WhenCondition,
    base: &str,
    stage: &str,
    job: Option<&str>,
    out: &mut Vec<Diagnostic>,
) {
    if let Some(event) = &when.event {
        if RunEvent::parse(event).is_none() {
            out.push(
                Diagnostic::error(
                    DiagnosticKind::InvalidValue,
                    format!(
                        "when.event '{event}' is not one of Push, PullRequest, Tag, Schedule, Manual"
                    ),
                )
                .at(format!("{base}/when/event"))
                .in_job(stage, job),
            );
        }
    }
    if let Some(status) = &when.status {
        if StatusCondition::parse(status).is_none() {
            out.push(
                Diagnostic::error(
                    DiagnosticKind::InvalidValue,
                    format!("when.status '{status}' is not one of success, failure, always"),
                )
                .at(format!("{base}/when/status"))
                .in_job(stage, job),
            );
        }
    }
}

/// The environment rules: reserved names, then what a process accepts.
fn check_env(name: &str, value: &str, job: &str) -> Option<Diagnostic> {
    if name.starts_with(RESERVED_ENV_PREFIX) {
        return Some(Diagnostic::error(
            DiagnosticKind::ReservedEnv,
            format!("environment variable '{name}' is reserved: {RESERVED_ENV_PREFIX}* names are set by Ferrous"),
        ));
    }
    // The rule is the runner's preflight rule; the message names the
    // variable without a job, because pipeline-level variables have none.
    check_environment_entry(job, name, value).err().map(|_| {
        Diagnostic::error(
            DiagnosticKind::InvalidValue,
            format!(
                "environment variable '{}' has an invalid name or value (empty name, '=' in \
                 the name, or a NUL byte)",
                name.escape_default()
            ),
        )
    })
}

fn rejection_diagnostic(rejection: &PreflightRejection, fallback: DiagnosticKind) -> Diagnostic {
    Diagnostic::error(
        DiagnosticKind::of_rejection(rejection).unwrap_or(fallback),
        rejection.to_string(),
    )
}

fn check_job(
    stage: &Stage,
    s: usize,
    job: &Job,
    j: usize,
    options: &PlanOptions,
    out: &mut Vec<Diagnostic>,
) {
    let base = job_path(s, j);
    let at = |d: Diagnostic, suffix: &str| {
        d.at(format!("{base}{suffix}"))
            .in_job(&stage.name, Some(&job.name))
    };

    if let Some(when) = &job.when {
        check_when(when, &base, &stage.name, Some(&job.name), out);
    }

    match check_image(
        &job.name,
        job.image.as_deref(),
        !job.commands.is_empty(),
        ExecutionOptions {
            ignore_image: options.ignore_image,
        },
    ) {
        Err(rejection @ PreflightRejection::UnsupportedImage { .. }) => out.push(at(
            rejection_diagnostic(&rejection, DiagnosticKind::UnsupportedFeature),
            "/image",
        )),
        Err(rejection) => out.push(at(
            rejection_diagnostic(&rejection, DiagnosticKind::InvalidValue),
            "/commands",
        )),
        Ok(()) => {
            if let Some(image) = &job.image {
                out.push(at(
                    Diagnostic::warning(
                        DiagnosticKind::ImageIgnored,
                        format!("image '{image}' ignored: the commands run on the host"),
                    ),
                    "/image",
                ));
            }
        }
    }

    for (index, command) in job.commands.iter().enumerate() {
        if let Err(rejection) = check_command(&job.name, index, command) {
            out.push(at(
                rejection_diagnostic(&rejection, DiagnosticKind::InvalidValue),
                &format!("/commands/{index}"),
            ));
        }
    }

    for (name, value) in &job.environment {
        if let Some(d) = check_env(name, value, &job.name) {
            out.push(at(d, &format!("/environment/{}", pointer_token(name))));
        }
    }

    if let Err(rejection) = check_working_directory(&job.name, job.working_directory.as_deref()) {
        out.push(at(
            rejection_diagnostic(&rejection, DiagnosticKind::WorkingDirectoryOutsideWorkspace),
            "/working_directory",
        ));
    }

    if job.timeout == Some(0) {
        out.push(at(
            Diagnostic::error(
                DiagnosticKind::InvalidValue,
                "timeout must be at least 1 second",
            ),
            "/timeout",
        ));
    }
    if let Some(retry) = job.retry.filter(|r| *r > MAX_RETRY) {
        out.push(at(
            Diagnostic::error(
                DiagnosticKind::InvalidValue,
                format!("retry {retry} exceeds the maximum of {MAX_RETRY}"),
            ),
            "/retry",
        ));
    }

    check_ignored_fields_and_needs(stage, job, j, &at, out);
}

/// The ignored fields (D5: `cache`, `artifacts`) and the forward-`needs`
/// rule (D2) of one job.
fn check_ignored_fields_and_needs(
    stage: &Stage,
    job: &Job,
    j: usize,
    at: &dyn Fn(Diagnostic, &str) -> Diagnostic,
    out: &mut Vec<Diagnostic>,
) {
    if let Some(cache) = &job.cache {
        match cache.policy.as_deref() {
            None | Some("pull" | "push" | "pull-push") => {}
            Some(policy) => out.push(at(
                Diagnostic::error(
                    DiagnosticKind::InvalidValue,
                    format!("cache.policy '{policy}' is not one of pull, push, pull-push"),
                ),
                "/cache/policy",
            )),
        }
        out.push(at(
            Diagnostic::warning(
                DiagnosticKind::IgnoredField,
                "cache is ignored: caching is not supported for local runs",
            ),
            "/cache",
        ));
    }
    if job.artifacts.is_some() {
        out.push(at(
            Diagnostic::warning(
                DiagnosticKind::IgnoredField,
                "artifacts are not collected locally; files stay in the workspace",
            ),
            "/artifacts",
        ));
    }

    if !stage.parallel {
        for (n, need) in job.needs.iter().enumerate() {
            let later = stage.jobs[j + 1..].iter().any(|other| &other.name == need);
            if later {
                out.push(at(
                    Diagnostic::error(
                        DiagnosticKind::NeedsForwardInSequentialStage,
                        format!(
                            "Job '{}' needs '{need}', which is declared later in the sequential \
                             stage '{}'; reorder the jobs or set parallel: true",
                            job.name, stage.name
                        ),
                    ),
                    &format!("/needs/{n}"),
                ));
            }
        }
    }
}

fn check_selection(
    config: &PipelineConfig,
    options: &PlanOptions,
    out: &mut Vec<Diagnostic>,
) -> Vec<JobKey> {
    let keys: HashMap<&str, JobKey> = config
        .stages
        .iter()
        .flat_map(|s| s.jobs.iter())
        .enumerate()
        .map(|(k, job)| (job.name.as_str(), JobKey(k)))
        .collect();
    let mut select = Vec::new();
    for name in &options.select {
        match keys.get(name.as_str()) {
            Some(&key) => select.push(key),
            None => out.push(Diagnostic::error(
                DiagnosticKind::UnknownJobSelected,
                format!("selected job '{name}' does not exist"),
            )),
        }
    }
    select
}

fn condition_of(stage: &Stage, job: &Job) -> JobCondition {
    let mut condition = JobCondition::default();
    for when in [stage.when.as_ref(), job.when.as_ref()]
        .into_iter()
        .flatten()
    {
        if let Some(branch) = &when.branch {
            condition.branches.push(branch.clone());
        }
        // Values were checked by `check_when`; nothing invalid gets here.
        if let Some(event) = when.event.as_deref().and_then(RunEvent::parse) {
            condition.events.push(event);
        }
        if let Some(status) = when.status.as_deref().and_then(StatusCondition::parse) {
            condition.statuses.push(status);
        }
    }
    condition
}

/// Build the jobs and their predecessor sets (D1): stage barrier, sequential
/// chaining, `needs`.
fn plan_jobs(config: &PipelineConfig, options: &PlanOptions) -> Vec<PlannedJob> {
    let keys: HashMap<&str, JobKey> = config
        .stages
        .iter()
        .flat_map(|s| s.jobs.iter())
        .enumerate()
        .map(|(k, job)| (job.name.as_str(), JobKey(k)))
        .collect();
    let mut jobs = Vec::new();
    let mut previous_stage: Vec<JobKey> = Vec::new();
    for stage in &config.stages {
        let mut this_stage = Vec::with_capacity(stage.jobs.len());
        for job in &stage.jobs {
            let key = JobKey(jobs.len());
            let mut predecessors: BTreeSet<JobKey> = previous_stage.iter().copied().collect();
            if !stage.parallel {
                if let Some(&prev) = this_stage.last() {
                    predecessors.insert(prev);
                }
            }
            predecessors.extend(job.needs.iter().filter_map(|n| keys.get(n.as_str())));
            let mut environment: Vec<(String, String)> = config
                .environment
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            environment.extend(job.environment.iter().map(|(k, v)| (k.clone(), v.clone())));
            let condition = condition_of(stage, job);
            let condition_holds =
                condition.branch_and_event_hold(options.event, options.branch.as_deref());
            jobs.push(PlannedJob {
                key,
                name: job.name.clone(),
                stage: stage.name.clone(),
                commands: job.commands.clone(),
                timeout: Duration::from_secs(job.timeout.unwrap_or(DEFAULT_JOB_TIMEOUT_SECS)),
                retry: job.retry.unwrap_or(0),
                working_directory: job.working_directory.clone(),
                environment,
                image: job.image.clone(),
                condition,
                condition_holds,
                predecessors,
                ancestors: BTreeSet::new(),
                selected: true,
            });
            this_stage.push(key);
        }
        previous_stage = this_stage;
    }
    jobs
}

/// Kahn's algorithm; among ready jobs the one declared first wins. `None` on
/// a cycle.
fn topological_order(jobs: &[PlannedJob]) -> Option<Vec<JobKey>> {
    let mut remaining: Vec<usize> = jobs.iter().map(|j| j.predecessors.len()).collect();
    let mut successors: Vec<Vec<JobKey>> = vec![Vec::new(); jobs.len()];
    for job in jobs {
        for pred in &job.predecessors {
            successors[pred.0].push(job.key);
        }
    }
    let mut ready: BTreeSet<JobKey> = jobs
        .iter()
        .filter(|j| j.predecessors.is_empty())
        .map(|j| j.key)
        .collect();
    let mut order = Vec::with_capacity(jobs.len());
    while let Some(key) = ready.pop_first() {
        order.push(key);
        for succ in &successors[key.0] {
            remaining[succ.0] -= 1;
            if remaining[succ.0] == 0 {
                ready.insert(*succ);
            }
        }
    }
    (order.len() == jobs.len()).then_some(order)
}

/// Branch glob: `*` matches any run of characters (including `/`), `?` one
/// character; everything else matches itself.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::value_objects::pipeline_config::{
        ArtifactConfig, CacheConfig, NotificationConfig, Trigger,
    };

    fn job(name: &str) -> Job {
        let mut job = Job::new(name.into());
        job.add_command(format!("echo {name}"));
        job
    }

    fn needs(mut job: Job, needs: &[&str]) -> Job {
        job.needs = needs.iter().map(|n| (*n).to_string()).collect();
        job
    }

    fn stage(name: &str, parallel: bool, jobs: Vec<Job>) -> Stage {
        let mut stage = Stage::new(name.into(), jobs);
        stage.parallel = parallel;
        stage
    }

    fn config(stages: Vec<Stage>) -> PipelineConfig {
        PipelineConfig::new(
            stages,
            vec![Trigger::Push {
                branches: vec!["main".into()],
            }],
        )
    }

    fn build(config: &PipelineConfig) -> ExecutionPlan {
        ExecutionPlan::build(config, &PlanOptions::default()).expect("valid plan")
    }

    fn reject(config: &PipelineConfig, options: &PlanOptions) -> Vec<Diagnostic> {
        ExecutionPlan::build(config, options)
            .expect_err("plan rejected")
            .diagnostics
    }

    fn preds(plan: &ExecutionPlan, name: &str) -> Vec<String> {
        let job = plan.job_by_name(name).unwrap();
        job.predecessors()
            .iter()
            .map(|k| plan.job(*k).name().to_string())
            .collect()
    }

    fn order(plan: &ExecutionPlan) -> Vec<&str> {
        plan.order().iter().map(|k| plan.job(*k).name()).collect()
    }

    #[test]
    fn stage_barriers_and_sequential_chaining() {
        let plan = build(&config(vec![
            stage("check", true, vec![job("fmt"), job("lint")]),
            stage("build", false, vec![job("compile"), job("package")]),
            stage("test", true, vec![job("unit"), job("e2e")]),
        ]));
        let none: [&str; 0] = [];
        assert_eq!(preds(&plan, "fmt"), none);
        assert_eq!(preds(&plan, "lint"), none, "parallel stage: no chaining");
        assert_eq!(preds(&plan, "compile"), ["fmt", "lint"]);
        assert_eq!(preds(&plan, "package"), ["fmt", "lint", "compile"]);
        assert_eq!(preds(&plan, "unit"), ["compile", "package"]);
        assert_eq!(
            order(&plan),
            ["fmt", "lint", "compile", "package", "unit", "e2e"]
        );
        let unit = plan.job_by_name("unit").unwrap();
        assert_eq!(unit.ancestors().len(), 4, "barriers are transitive");
    }

    #[test]
    fn needs_adds_edges_inside_a_parallel_stage_and_orders_deterministically() {
        let plan = build(&config(vec![stage(
            "all",
            true,
            vec![needs(job("a"), &["c"]), job("b"), job("c")],
        )]));
        assert_eq!(preds(&plan, "a"), ["c"]);
        assert_eq!(order(&plan), ["b", "c", "a"]);
        // Same IR, same plan.
        assert_eq!(
            plan,
            build(&config(vec![stage(
                "all",
                true,
                vec![needs(job("a"), &["c"]), job("b"), job("c")],
            )]))
        );
    }

    #[test]
    fn needs_on_an_earlier_job_is_accepted() {
        let plan = build(&config(vec![
            stage("one", false, vec![job("a")]),
            stage("two", false, vec![job("b"), needs(job("c"), &["a", "b"])]),
        ]));
        assert_eq!(preds(&plan, "c"), ["a", "b"]);
    }

    #[test]
    fn forward_needs_in_a_sequential_stage_is_rejected_with_its_path() {
        let diags = reject(
            &config(vec![
                stage("setup", false, vec![job("init")]),
                stage(
                    "check",
                    false,
                    vec![needs(job("lint"), &["fmt"]), job("fmt")],
                ),
            ]),
            &PlanOptions::default(),
        );
        assert_eq!(diags.len(), 1);
        let d = &diags[0];
        assert_eq!(d.kind, DiagnosticKind::NeedsForwardInSequentialStage);
        assert_eq!(d.path.as_deref(), Some("/stages/1/jobs/0/needs/0"));
        assert_eq!(d.stage.as_deref(), Some("check"));
        assert_eq!(d.job.as_deref(), Some("lint"));
    }

    #[test]
    fn invalid_ir_is_reported_together_with_local_rule_errors() {
        let mut bad = job("a");
        bad.timeout = Some(0);
        let mut cfg = config(vec![stage("s", true, vec![needs(bad, &["missing"])])]);
        cfg.version = "2.0".into();
        let diags = reject(&cfg, &PlanOptions::default());
        let kinds: Vec<_> = diags.iter().map(|d| d.kind).collect();
        assert!(kinds.contains(&DiagnosticKind::IrInvalid), "{kinds:?}");
        assert!(kinds.contains(&DiagnosticKind::UnsupportedVersion));
        assert!(kinds.contains(&DiagnosticKind::InvalidValue));
        let ir = diags
            .iter()
            .find(|d| d.kind == DiagnosticKind::IrInvalid)
            .unwrap();
        assert!(ir.path.is_none());
    }

    #[test]
    fn every_local_rule_error_is_collected_with_paths() {
        let mut a = job("a");
        a.image = Some("rust:1.75".into());
        a.working_directory = Some("../outside".into());
        a.retry = Some(4);
        a.environment.insert("FERROUS_RUN_ID".into(), "x".into());
        a.environment.insert("BAD=KEY".into(), "x".into());
        a.when = Some(WhenCondition {
            branch: None,
            event: Some("push".into()),
            status: Some("sometimes".into()),
        });
        a.cache = Some(CacheConfig {
            key: "k".into(),
            paths: vec!["target".into()],
            policy: Some("both".into()),
        });
        let mut b = Job::new("b".into());
        b.image = Some("alpine".into());
        let mut c = job("c");
        c.commands.push("echo \0".into());
        let mut cfg = config(vec![stage("s", true, vec![a, b, c])]);
        cfg.environment.insert("FERROUS_LOCAL".into(), "1".into());

        let diags = reject(&cfg, &PlanOptions::default());
        let errors: Vec<(DiagnosticKind, Option<&str>)> = diags
            .iter()
            .filter(|d| d.is_error())
            .map(|d| (d.kind, d.path.as_deref()))
            .collect();
        let expected = [
            (
                DiagnosticKind::ReservedEnv,
                Some("/environment/FERROUS_LOCAL"),
            ),
            (
                DiagnosticKind::InvalidValue,
                Some("/stages/0/jobs/0/when/event"),
            ),
            (
                DiagnosticKind::InvalidValue,
                Some("/stages/0/jobs/0/when/status"),
            ),
            (
                DiagnosticKind::UnsupportedFeature,
                Some("/stages/0/jobs/0/image"),
            ),
            (
                DiagnosticKind::InvalidValue,
                Some("/stages/0/jobs/0/environment/BAD=KEY"),
            ),
            (
                DiagnosticKind::ReservedEnv,
                Some("/stages/0/jobs/0/environment/FERROUS_RUN_ID"),
            ),
            (
                DiagnosticKind::WorkingDirectoryOutsideWorkspace,
                Some("/stages/0/jobs/0/working_directory"),
            ),
            (DiagnosticKind::InvalidValue, Some("/stages/0/jobs/0/retry")),
            (
                DiagnosticKind::InvalidValue,
                Some("/stages/0/jobs/0/cache/policy"),
            ),
            (
                DiagnosticKind::UnsupportedFeature,
                Some("/stages/0/jobs/1/commands"),
            ),
            (
                DiagnosticKind::InvalidValue,
                Some("/stages/0/jobs/2/commands/1"),
            ),
        ];
        assert_eq!(errors, expected);
        assert!(diags
            .iter()
            .any(|d| d.kind == DiagnosticKind::IgnoredField && !d.is_error()));
    }

    #[test]
    fn ignore_image_turns_the_image_error_into_a_warning_but_not_for_image_only_jobs() {
        let mut a = job("a");
        a.image = Some("rust:1.75".into());
        let options = PlanOptions {
            ignore_image: true,
            ..PlanOptions::default()
        };
        let plan =
            ExecutionPlan::build(&config(vec![stage("s", false, vec![a.clone()])]), &options)
                .unwrap();
        assert_eq!(plan.warnings().len(), 1);
        assert_eq!(plan.warnings()[0].kind, DiagnosticKind::ImageIgnored);
        assert_eq!(plan.job(JobKey(0)).image(), Some("rust:1.75"));
        assert!(plan.execution_options().ignore_image);

        let mut b = Job::new("b".into());
        b.image = Some("alpine".into());
        let diags = reject(&config(vec![stage("s", false, vec![a, b])]), &options);
        assert!(diags
            .iter()
            .any(|d| d.is_error() && d.kind == DiagnosticKind::UnsupportedFeature));
    }

    #[test]
    fn ignored_fields_are_warnings_and_resolved_values_are_defaults() {
        let mut a = job("a");
        a.artifacts = Some(ArtifactConfig {
            paths: vec!["out".into()],
            exclude: vec![],
            name: None,
            expire_in: None,
        });
        a.cache = Some(CacheConfig {
            key: "k".into(),
            paths: vec![],
            policy: Some("pull-push".into()),
        });
        a.retry = Some(3);
        let mut cfg = config(vec![stage("s", false, vec![a, job("b")])]);
        cfg.notifications = Some(NotificationConfig {
            email: None,
            slack: None,
            webhooks: vec![],
        });
        cfg.environment.insert("SHARED".into(), "p".into());
        cfg.stages[0].jobs[1]
            .environment
            .insert("SHARED".into(), "j".into());
        let plan = build(&cfg);
        let kinds: Vec<_> = plan.warnings().iter().map(|d| d.path.clone()).collect();
        assert_eq!(
            kinds,
            [
                Some("/notifications".to_string()),
                Some("/stages/0/jobs/0/cache".to_string()),
                Some("/stages/0/jobs/0/artifacts".to_string()),
            ]
        );
        let a = plan.job(JobKey(0));
        assert_eq!(a.retry(), 3);
        assert_eq!(a.timeout(), Duration::from_secs(DEFAULT_JOB_TIMEOUT_SECS));
        assert_eq!(
            plan.job(JobKey(1)).environment(),
            [
                ("SHARED".to_string(), "p".to_string()),
                ("SHARED".to_string(), "j".to_string())
            ],
            "job environment comes after (and overrides) the pipeline's"
        );
    }

    #[test]
    fn conditions_combine_stage_and_job_and_evaluate_branch_and_event() {
        let mut deploy = job("deploy");
        deploy.when = Some(WhenCondition {
            branch: Some("release/*".into()),
            event: None,
            status: Some("always".into()),
        });
        let mut s = stage("ship", false, vec![deploy, job("other")]);
        s.when = Some(WhenCondition {
            branch: None,
            event: Some("Manual".into()),
            status: None,
        });
        let cfg = config(vec![s]);
        let on = |branch: Option<&str>| {
            ExecutionPlan::build(
                &cfg,
                &PlanOptions {
                    branch: branch.map(str::to_string),
                    ..PlanOptions::default()
                },
            )
            .unwrap()
        };
        assert!(on(Some("release/1.0/rc")).job(JobKey(0)).condition_holds());
        assert!(!on(Some("main")).job(JobKey(0)).condition_holds());
        assert!(!on(None).job(JobKey(0)).condition_holds());
        assert!(on(None).job(JobKey(1)).condition_holds(), "Manual event");
        assert_eq!(
            on(None).job(JobKey(0)).condition().effective_statuses(),
            [StatusCondition::Always]
        );
        assert_eq!(
            on(None).job(JobKey(1)).condition().effective_statuses(),
            [StatusCondition::Success]
        );
    }

    #[test]
    fn selection_adds_transitive_predecessors_and_rejects_unknown_names() {
        let cfg = config(vec![
            stage("a", false, vec![job("x"), job("y")]),
            stage("b", true, vec![job("p"), job("q")]),
        ]);
        let plan = ExecutionPlan::build(
            &cfg,
            &PlanOptions {
                select: vec!["p".into()],
                ..PlanOptions::default()
            },
        )
        .unwrap();
        let selected: Vec<_> = plan
            .jobs()
            .iter()
            .filter(|j| j.is_selected())
            .map(PlannedJob::name)
            .collect();
        assert_eq!(selected, ["x", "y", "p"]);
        assert!(plan.is_partial());

        let diags = reject(
            &cfg,
            &PlanOptions {
                select: vec!["nope".into()],
                ..PlanOptions::default()
            },
        );
        assert_eq!(diags[0].kind, DiagnosticKind::UnknownJobSelected);
    }

    #[test]
    fn graph_digest_ignores_selection_but_not_what_runs() {
        let cfg = config(vec![
            stage("a", false, vec![job("x"), job("y")]),
            stage("b", true, vec![job("p"), job("q")]),
        ]);
        let full = build(&cfg);
        let digest = full.graph_digest();
        assert!(digest.starts_with("sha256:"));
        assert_eq!(digest.len(), "sha256:".len() + 64);
        assert_eq!(digest, build(&cfg).graph_digest(), "deterministic");

        let selected = ExecutionPlan::build(
            &cfg,
            &PlanOptions {
                select: vec!["p".into()],
                ..PlanOptions::default()
            },
        )
        .unwrap();
        assert_eq!(selected.graph_digest(), digest, "selection is excluded");

        let other_branch = ExecutionPlan::build(
            &cfg,
            &PlanOptions {
                branch: Some("main".into()),
                ..PlanOptions::default()
            },
        )
        .unwrap();
        assert_ne!(other_branch.graph_digest(), digest, "branch is included");

        let mut changed = cfg.clone();
        changed.stages[1].jobs[1].commands = vec!["echo other".into()];
        assert_ne!(
            build(&changed).graph_digest(),
            digest,
            "commands are included"
        );
    }

    #[test]
    fn glob_matching() {
        assert!(glob_match("main", "main"));
        assert!(!glob_match("main", "mainline"));
        assert!(glob_match("release/*", "release/1.0/rc"));
        assert!(glob_match("*", ""));
        assert!(glob_match("v?.*", "v1.2"));
        assert!(!glob_match("v?", "v10"));
        assert!(glob_match("*-fix*", "feature/a-fix-b"));
    }
}
