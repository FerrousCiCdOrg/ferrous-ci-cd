//! Workflow tests for run state (#100, spec 08): runs executed by the real
//! host runner are persisted under `.ferrous/state/`, and a separate store
//! instance on the same directory (standing in for a later CLI, MCP or TUI
//! process) reads them back, follows them live, cancels them, and recovers
//! them after their owner crashed.
//!
//! Synchronisation uses ready files written by the commands themselves, never
//! timing assumptions; every wait has a wide bound so slow CI runners do not
//! flake. Windows execution is deferred (spec 08, D11), so these tests are
//! Unix-only.
#![cfg(unix)]

use ferrous_ci_cd::application::use_cases::local_run::CoordinatorSettings;
use ferrous_ci_cd::application::use_cases::run_state::{
    LocalRunError, RunQueries, RunStateService, StartRun,
};
use ferrous_ci_cd::domain::execution::store::{LogRange, LogSliceRequest, RunStoreError};
use ferrous_ci_cd::domain::execution::{
    Caller, CancellationToken, DefinitionIdentity, ExecutionPlan, JobStatus, OutputLimits,
    OutputStream, PlanOptions, Redactor, RunEventRecord, RunEventType, RunRepository, RunState,
    SkipReason, StepRunStatus,
};
use ferrous_ci_cd::domain::value_objects::pipeline_config::{Job, PipelineConfig, Stage, Trigger};
use ferrous_ci_cd::infrastructure::git::FsWorkspaceInspector;
use ferrous_ci_cd::infrastructure::process::HostProcessRunner;
use ferrous_ci_cd::infrastructure::storage::FileRunStore;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Generous bound for anything a slow runner has to do.
const WAIT: Duration = Duration::from_secs(30);

fn job(name: &str, commands: &[&str]) -> Job {
    let mut job = Job::new(name.into());
    job.commands = commands.iter().map(|c| (*c).to_string()).collect();
    job
}

fn pipeline(stages: Vec<(&str, Vec<Job>)>) -> PipelineConfig {
    PipelineConfig::new(
        stages
            .into_iter()
            .map(|(name, jobs)| Stage::new(name.into(), jobs))
            .collect(),
        vec![Trigger::Manual],
    )
}

fn runner() -> Arc<HostProcessRunner> {
    Arc::new(
        HostProcessRunner::new()
            .with_kill_grace(Duration::from_millis(300))
            .with_drain_timeout(Duration::from_millis(500)),
    )
}

struct Workspace {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Workspace {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        Self { _dir: dir, root }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// A store instance of its own: what another process would open.
    fn store(&self) -> Arc<FileRunStore> {
        Arc::new(FileRunStore::new(&self.root))
    }

    fn service(&self) -> RunStateService {
        RunStateService::new(
            self.store(),
            Arc::new(FsWorkspaceInspector::new()),
            "test-host",
        )
    }

    fn queries(&self) -> RunQueries {
        RunQueries::new(self.store())
    }

    fn start(&self, config: &PipelineConfig) -> StartRun {
        self.start_with_limits(config, OutputLimits::default())
    }

    fn start_with_limits(&self, config: &PipelineConfig, limits: OutputLimits) -> StartRun {
        let mut settings = CoordinatorSettings::new(&self.root);
        settings.output_limits = limits;
        StartRun {
            plan: ExecutionPlan::build(config, &PlanOptions::default()).expect("valid plan"),
            caller: Caller::Cli,
            definition: DefinitionIdentity::new("pipeline.yaml", b"definition", config),
            settings,
            parent_run_id: None,
        }
    }
}

async fn wait_for_file(path: &Path) {
    let deadline = Instant::now() + WAIT;
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn slice(
    job: &str,
    attempt: u32,
    step: usize,
    stream: OutputStream,
    range: LogRange,
) -> LogSliceRequest {
    LogSliceRequest {
        job: job.into(),
        attempt,
        step,
        stream,
        range,
    }
}

fn all_bytes(offset: u64) -> LogRange {
    LogRange::Bytes {
        offset,
        limit: 1024 * 1024,
    }
}

/// Events are numbered 1, 2, 3, … without gaps.
fn assert_consecutive(events: &[RunEventRecord]) {
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event.seq, index as u64 + 1, "event {index}: {event:?}");
    }
}

fn kinds(events: &[RunEventRecord]) -> Vec<RunEventType> {
    events.iter().map(|e| e.kind).collect()
}

fn position(events: &[RunEventRecord], kind: RunEventType, job: &str, step: Option<u64>) -> usize {
    events
        .iter()
        .position(|e| {
            e.kind == kind && e.data["job"] == job && step.is_none_or(|s| e.data["step"] == s)
        })
        .unwrap_or_else(|| panic!("no {kind:?} for {job}/{step:?}"))
}

#[tokio::test]
async fn a_later_process_reads_a_prior_run_its_ordered_events_and_logs() {
    let ws = Workspace::new();
    let config = pipeline(vec![
        (
            "build",
            vec![job(
                "build",
                &["echo hello-out; echo hello-err >&2", "true"],
            )],
        ),
        (
            "test",
            vec![
                job(
                    "test",
                    &["echo before; echo boom >&2; exit 3", "echo never"],
                ),
                job("after", &["echo after"]),
            ],
        ),
    ]);
    let active = ws
        .service()
        .begin(runner(), ws.start(&config))
        .await
        .unwrap();
    let run_id = active.run_id();
    let finished = active.execute(&CancellationToken::new()).await.unwrap();
    assert_eq!(finished.status(), RunState::Failed);

    // A fresh store on the same directory, as a later invocation would open.
    let queries = ws.queries();
    let prefix = &run_id.to_string()[..8];
    let run = queries.get(prefix).await.unwrap();
    assert_eq!(run.run_id(), run_id);
    assert_eq!(run.status(), RunState::Failed, "derived from exit code 3");
    let test = run.job("test").unwrap();
    assert_eq!(test.status, JobStatus::Failed);
    assert_eq!(test.attempts[0].steps[0].exit_code, Some(3));
    assert_eq!(test.attempts[0].steps[0].status, StepRunStatus::Failed);
    assert_eq!(test.attempts[0].steps[1].status, StepRunStatus::NotRun);
    let after = run.job("after").unwrap();
    assert_eq!(after.skip_reason, Some(SkipReason::DependencyFailed));
    let build = run.job("build").unwrap();
    assert_eq!(build.status, JobStatus::Succeeded);
    assert_eq!(build.attempts[0].steps[0].logs.stdout.bytes, 10);
    assert!(build.attempts[0].steps[0].process_group.is_none());

    let failure = &run.failures()[0];
    assert_eq!((failure.job.as_str(), failure.step), ("test", 0));
    assert_eq!(failure.exit_code, Some(3));
    let excerpt = failure.excerpt.as_ref().unwrap();
    assert_eq!(excerpt.stream, OutputStream::Stderr);
    assert_eq!(excerpt.lines, ["boom"]);
    assert!(!run.verdict().unwrap().commit_ready);
    assert!(run.source().digest.starts_with("sha256:"));
    assert!(run.plan().graph_digest.starts_with("sha256:"));

    let events = queries.events("latest", 0, None).await.unwrap().events;
    assert_consecutive(&events);
    assert_eq!(events[0].kind, RunEventType::RunQueued);
    assert_eq!(events.last().unwrap().kind, RunEventType::RunFinished);
    assert_eq!(events.last().unwrap().data["status"], "failed");
    for (job, steps) in [("build", 2), ("test", 1)] {
        for step in 0..steps {
            let started = position(&events, RunEventType::StepStarted, job, Some(step));
            let finished = position(&events, RunEventType::StepFinished, job, Some(step));
            assert!(started < finished, "{job}/{step}");
        }
    }
    assert!(
        position(&events, RunEventType::StepFinished, "build", Some(0))
            < position(&events, RunEventType::StepStarted, "build", Some(1)),
        "steps are reported in order"
    );
    assert!(kinds(&events).contains(&RunEventType::JobSkipped));
    let page = queries.events("latest", 3, Some(2)).await.unwrap();
    assert_eq!(
        page.events.iter().map(|e| e.seq).collect::<Vec<_>>(),
        [4, 5]
    );
    assert_eq!(page.next_after, 5);

    let out = queries
        .log(
            "latest",
            &slice("build", 1, 0, OutputStream::Stdout, all_bytes(0)),
        )
        .await
        .unwrap();
    assert_eq!(out.data, b"hello-out\n");
    assert!(out.eof);
    let err = queries
        .log(
            "latest",
            &slice("build", 1, 0, OutputStream::Stderr, all_bytes(0)),
        )
        .await
        .unwrap();
    assert_eq!(err.data, b"hello-err\n");
    assert_eq!(queries.list().await.unwrap().len(), 1);
    assert!(matches!(
        queries.get("ffffffff").await,
        Err(LocalRunError::Store(RunStoreError::NotFound(_)))
    ));
}

#[tokio::test]
async fn one_active_run_per_workspace_even_with_concurrent_starts() {
    let ws = Workspace::new();
    let config = pipeline(vec![("only", vec![job("only", &["true"])])]);
    let service = ws.service();
    let other = ws.service();
    let (a, b) = tokio::join!(
        service.begin(runner(), ws.start(&config)),
        other.begin(runner(), ws.start(&config)),
    );
    let (winner, loser) = match (a, b) {
        (Ok(active), Err(error)) | (Err(error), Ok(active)) => (active, error),
        (a, b) => panic!("exactly one start must win: {a:?} / {b:?}"),
    };
    assert_eq!(loser.code(), "workspace_busy");
    assert_eq!(loser.run_id(), Some(winner.run_id()));

    let first = winner.run_id();
    winner.execute(&CancellationToken::new()).await.unwrap();
    let second = service.begin(runner(), ws.start(&config)).await.unwrap();
    assert_ne!(second.run_id(), first);
    second.execute(&CancellationToken::new()).await.unwrap();
}

#[tokio::test]
async fn an_owner_that_died_before_starting_does_not_block_the_workspace() {
    let ws = Workspace::new();
    let config = pipeline(vec![("only", vec![job("only", &["true"])])]);
    let abandoned = ws
        .service()
        .begin(runner(), ws.start(&config))
        .await
        .unwrap();
    let abandoned_id = abandoned.run_id();
    // Dropping the handle closes the owner lock, as a process exit would.
    drop(abandoned);

    let next = ws
        .service()
        .begin(runner(), ws.start(&config))
        .await
        .unwrap();
    next.execute(&CancellationToken::new()).await.unwrap();
    let recovered = ws.queries().get(&abandoned_id.to_string()).await.unwrap();
    assert_eq!(recovered.status(), RunState::Interrupted);
    assert_eq!(
        recovered.job("only").unwrap().skip_reason,
        Some(SkipReason::RunCancelled)
    );
}

#[tokio::test]
async fn a_crashed_owner_is_recovered_as_interrupted_despite_a_torn_event_line() {
    let ws = Workspace::new();
    let ready = ws.path("ready");
    let command = format!("echo started >&2; touch '{}'; sleep 60", ready.display());
    let config = pipeline(vec![
        ("work", vec![job("work", &[&command, "echo next"])]),
        ("later", vec![job("later", &["true"])]),
    ]);
    let active = ws
        .service()
        .begin(runner(), ws.start(&config))
        .await
        .unwrap();
    let run_id = active.run_id();
    let owner = tokio::spawn(async move { active.execute(&CancellationToken::new()).await });
    wait_for_file(&ready).await;

    // While the owner runs, readers see a live, running run. The child can
    // touch its ready file before the runner records the start, so wait
    // for the persisted step state.
    let deadline = Instant::now() + WAIT;
    let group = loop {
        let live = ws.queries().get("latest").await.unwrap();
        assert_eq!(live.status(), RunState::Running);
        let step = live.step("work", 1, 0).unwrap();
        if step.status == StepRunStatus::Running {
            break step.process_group;
        }
        assert!(
            Instant::now() < deadline,
            "the step start was never recorded"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(
        group.is_some_and(|g| g > 0),
        "the running step's group is recorded"
    );
    // And its first output reached the log (for the failure excerpt).
    let deadline = Instant::now() + WAIT;
    while ws
        .queries()
        .log(
            "latest",
            &slice("work", 1, 0, OutputStream::Stderr, all_bytes(0)),
        )
        .await
        .unwrap()
        .data
        .is_empty()
    {
        assert!(Instant::now() < deadline, "the output was never stored");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Crash: the owner's future is dropped (its processes are killed by the
    // runner's guard, its lock closed), and it dies in the middle of an
    // event append.
    owner.abort();
    assert!(owner.await.unwrap_err().is_cancelled());
    let events_path = ws.store().run_dir(run_id).join("events.jsonl");
    let mut torn = std::fs::read(&events_path).unwrap();
    torn.extend_from_slice(br#"{"schema":"ferrous.run-ev"#);
    std::fs::write(&events_path, &torn).unwrap();
    std::fs::write(ws.store().run_dir(run_id).join("run.json.tmp"), b"{\"half").unwrap();

    // Readers ignore the torn line without taking any lock.
    let store = ws.store();
    let raw = store.read_events(run_id, 0, 1000).await.unwrap();
    assert_consecutive(&raw.events);

    // The next read recovers the run once the lock is free.
    let deadline = Instant::now() + WAIT;
    let run = loop {
        let run = ws.queries().get(&run_id.to_string()).await.unwrap();
        if run.status() != RunState::Running {
            break run;
        }
        assert!(
            Instant::now() < deadline,
            "the owner lock was never released"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(run.status(), RunState::Interrupted);
    let work = run.job("work").unwrap();
    assert_eq!(work.status, JobStatus::Interrupted);
    assert_eq!(work.attempts[0].steps[0].status, StepRunStatus::Interrupted);
    assert_eq!(work.attempts[0].steps[1].status, StepRunStatus::NotRun);
    assert_eq!(
        run.job("later").unwrap().skip_reason,
        Some(SkipReason::RunCancelled)
    );
    assert_eq!(run.possibly_orphaned().len(), 1);
    assert_eq!(Some(run.possibly_orphaned()[0].process_group), group);
    assert_eq!(run.failures().len(), 1);
    let excerpt = run.failures()[0]
        .excerpt
        .as_ref()
        .expect("recovery attaches an excerpt");
    assert_eq!(excerpt.lines, ["started"]);

    let events = ws.queries().events("latest", 0, None).await.unwrap().events;
    assert_consecutive(&events);
    assert_eq!(events.last().unwrap().kind, RunEventType::RunInterrupted);
    let text = std::fs::read_to_string(&events_path).unwrap();
    assert!(
        text.ends_with('\n'),
        "the torn line was removed on recovery"
    );
    for line in text.lines() {
        serde_json::from_str::<RunEventRecord>(line).expect("every line parses");
    }

    // Recovery happens once; a recovered run is terminal for everyone.
    let again = ws.queries().get("latest").await.unwrap();
    assert_eq!(again, run);
    let cancel = ws.queries().cancel("latest").await.unwrap();
    assert!(!cancel.requested);
    assert_eq!(cancel.status, RunState::Interrupted);
}

#[tokio::test]
async fn a_corrupt_snapshot_is_reported_and_does_not_hide_other_runs() {
    let ws = Workspace::new();
    let config = pipeline(vec![("only", vec![job("only", &["true"])])]);
    let active = ws
        .service()
        .begin(runner(), ws.start(&config))
        .await
        .unwrap();
    active.execute(&CancellationToken::new()).await.unwrap();

    let broken = "0f8c1b0e-6c1e-4c4b-9f3a-2a7e0f5d9b11";
    let dir = ws.root.join(".ferrous/state/runs").join(broken);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("run.json"),
        br#"{"schema":"ferrous.run-result/v1","run_"#,
    )
    .unwrap();

    let queries = ws.queries();
    assert_eq!(queries.list().await.unwrap().len(), 1, "the readable run");
    let error = queries.get(broken).await.unwrap_err();
    assert_eq!(error.code(), "state_io");
    assert!(error.to_string().contains("run.json"), "{error}");
}

#[tokio::test]
async fn concurrent_readers_follow_a_live_run() {
    let ws = Workspace::new();
    let ready = ws.path("ready");
    let go = ws.path("go");
    let command = format!(
        "i=1; while [ $i -le 40 ]; do echo line $i; i=$((i+1)); done; touch '{}'; \
         while [ ! -f '{}' ]; do sleep 0.02; done; echo done",
        ready.display(),
        go.display()
    );
    let config = pipeline(vec![("only", vec![job("only", &[&command])])]);
    let active = ws
        .service()
        .begin(runner(), ws.start(&config))
        .await
        .unwrap();
    let owner = tokio::spawn(async move { active.execute(&CancellationToken::new()).await });
    wait_for_file(&ready).await;
    // The child writes before the runner drains its pipes; wait until the
    // output is stored.
    let deadline = Instant::now() + WAIT;
    loop {
        let log = ws
            .queries()
            .log(
                "latest",
                &slice("only", 1, 0, OutputStream::Stdout, all_bytes(0)),
            )
            .await
            .unwrap();
        if log.data.ends_with(b"line 40\n") {
            break;
        }
        assert!(Instant::now() < deadline, "the output was never stored");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Several readers at once while the step runs.
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let queries = ws.queries();
            tokio::spawn(async move {
                let events = queries.events("latest", 0, None).await.unwrap().events;
                let log = queries
                    .log(
                        "latest",
                        &slice("only", 1, 0, OutputStream::Stdout, all_bytes(0)),
                    )
                    .await
                    .unwrap();
                (events, log)
            })
        })
        .collect();
    for reader in readers {
        let (events, log) = reader.await.unwrap();
        assert_consecutive(&events);
        assert!(kinds(&events).contains(&RunEventType::StepStarted));
        assert!(!kinds(&events).contains(&RunEventType::RunFinished));
        assert!(!log.eof, "the step is still running");
        let text = String::from_utf8(log.data).unwrap();
        assert!(text.starts_with("line 1\n") && text.contains("line 40\n"));
    }
    let cursor = ws
        .queries()
        .events("latest", 0, None)
        .await
        .unwrap()
        .next_after;

    std::fs::write(&go, b"").unwrap();
    let run = tokio::time::timeout(WAIT, owner)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(run.status(), RunState::Succeeded);

    // Resuming from the cursor misses nothing.
    let rest = ws.queries().events("latest", cursor, None).await.unwrap();
    assert_eq!(rest.events.first().unwrap().seq, cursor + 1);
    assert_eq!(rest.events.last().unwrap().kind, RunEventType::RunFinished);
    let tail = ws
        .queries()
        .log(
            "latest",
            &slice(
                "only",
                1,
                0,
                OutputStream::Stdout,
                LogRange::Tail { lines: 2 },
            ),
        )
        .await
        .unwrap();
    assert_eq!(tail.data, b"line 40\ndone\n");
    assert_eq!(tail.first_line, Some(40));
    assert!(tail.eof);
}

#[tokio::test]
async fn another_process_cancels_an_active_run() {
    let ws = Workspace::new();
    let ready = ws.path("ready");
    let command = format!("touch '{}'; sleep 60", ready.display());
    let config = pipeline(vec![
        ("work", vec![job("work", &[&command])]),
        ("later", vec![job("later", &["true"])]),
    ]);
    let active = ws
        .service()
        .begin(runner(), ws.start(&config))
        .await
        .unwrap();
    let owner = tokio::spawn(async move { active.execute(&CancellationToken::new()).await });
    wait_for_file(&ready).await;

    let outcome = ws.queries().cancel("latest").await.unwrap();
    assert!(outcome.requested);
    assert_eq!(outcome.status, RunState::Running);
    // Idempotent while the owner reacts.
    ws.queries().cancel("latest").await.unwrap();

    let run = tokio::time::timeout(WAIT, owner)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(run.status(), RunState::Cancelled);
    assert!(run.cancel_requested());
    assert_eq!(run.job("work").unwrap().status, JobStatus::Cancelled);
    assert_eq!(
        run.job("later").unwrap().skip_reason,
        Some(SkipReason::RunCancelled)
    );
    let events = ws.queries().events("latest", 0, None).await.unwrap().events;
    let requested = kinds(&events)
        .iter()
        .filter(|k| **k == RunEventType::RunCancelRequested)
        .count();
    assert_eq!(requested, 1, "recorded once");

    let after = ws.queries().cancel("latest").await.unwrap();
    assert!(!after.requested);
    assert_eq!(after.status, RunState::Cancelled);
}

#[tokio::test]
async fn retention_keeps_the_newest_runs() {
    let ws = Workspace::new();
    let config = pipeline(vec![("only", vec![job("only", &["true"])])]);
    let store = Arc::new(FileRunStore::new(&ws.root).with_retention(3));
    let service = RunStateService::new(
        store.clone(),
        Arc::new(FsWorkspaceInspector::new()),
        "test-host",
    );
    let mut ids = Vec::new();
    for _ in 0..5 {
        let active = service.begin(runner(), ws.start(&config)).await.unwrap();
        ids.push(active.run_id());
        active.execute(&CancellationToken::new()).await.unwrap();
    }
    let kept: Vec<_> = ws
        .queries()
        .list()
        .await
        .unwrap()
        .iter()
        .map(ferrous_ci_cd::domain::execution::Run::run_id)
        .collect();
    assert_eq!(kept, [ids[4], ids[3], ids[2]]);
    assert!(!store.run_dir(ids[0]).exists());
}

#[tokio::test]
async fn disk_errors_are_returned_with_context() {
    let ws = Workspace::new();
    std::fs::create_dir_all(ws.path(".ferrous")).unwrap();
    // A file where the state directory should be.
    std::fs::write(ws.path(".ferrous/state"), b"not a directory").unwrap();
    let config = pipeline(vec![("only", vec![job("only", &["true"])])]);
    let error = ws
        .service()
        .begin(runner(), ws.start(&config))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "state_io");
    assert!(error.to_string().contains(".ferrous/state"), "{error}");
}

#[tokio::test]
async fn logs_are_bounded_and_secrets_redacted_before_persistence() {
    let ws = Workspace::new();
    let config = pipeline(vec![(
        "only",
        vec![job(
            "only",
            &["printf 'key=hunter2-'; printf 'secret\\n'; head -c 20000 /dev/zero | tr '\\0' x"],
        )],
    )]);
    let limits = OutputLimits {
        head_bytes: 64,
        tail_bytes: 64,
    };
    let service = ws
        .service()
        .with_redactor(Redactor::new(["hunter2-secret"]).unwrap());
    let active = service
        .begin(runner(), ws.start_with_limits(&config, limits))
        .await
        .unwrap();
    let run = active.execute(&CancellationToken::new()).await.unwrap();
    let logs = run.job("only").unwrap().attempts[0].steps[0].logs;
    let total = "key=***\n".len() as u64 + 20000;
    assert_eq!(logs.stdout.bytes, total);
    assert!(logs.stdout.truncated);
    assert_eq!(logs.stdout.dropped_bytes, total - 128);

    let queries = ws.queries();
    let head = queries
        .log(
            "latest",
            &slice("only", 1, 0, OutputStream::Stdout, all_bytes(0)),
        )
        .await
        .unwrap();
    assert!(head.data.starts_with(b"key=***\nxxx"));
    assert_eq!(head.data.len(), 64);
    assert_eq!(head.next_offset, 64);
    let gap = queries
        .log(
            "latest",
            &slice("only", 1, 0, OutputStream::Stdout, all_bytes(100)),
        )
        .await
        .unwrap();
    assert!(gap.dropped);
    assert_eq!(gap.next_offset, total - 64);
    let tail = queries
        .log(
            "latest",
            &slice(
                "only",
                1,
                0,
                OutputStream::Stdout,
                all_bytes(gap.next_offset),
            ),
        )
        .await
        .unwrap();
    assert_eq!(tail.data, vec![b'x'; 64]);
    assert!(tail.eof);
    let too_big = queries
        .log(
            "latest",
            &slice(
                "only",
                1,
                0,
                OutputStream::Stdout,
                LogRange::Bytes {
                    offset: 0,
                    limit: 2 * 1024 * 1024,
                },
            ),
        )
        .await
        .unwrap_err();
    assert_eq!(too_big.code(), "invalid_argument");

    let state = ws.path(".ferrous/state");
    let mut stored = 0;
    let mut stack = vec![state.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let bytes = std::fs::read(&path).unwrap();
            assert!(
                !bytes.windows(14).any(|w| w == b"hunter2-secret"),
                "secret persisted in {}",
                path.display()
            );
            if path.to_string_lossy().contains("/logs/") {
                stored += bytes.len();
            }
        }
    }
    assert!(stored <= 64 + 64 + 16, "{stored} log bytes on disk");
    assert_eq!(
        std::fs::read_to_string(state.join(".gitignore")).unwrap(),
        "*\n"
    );
}
