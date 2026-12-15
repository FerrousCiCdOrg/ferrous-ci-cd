//! Process tests for the host command runner (#98, spec 08).
//!
//! Every test runs real `/bin/sh` commands in a temporary workspace. Process
//! tests are Unix-only (Windows host execution is deferred); on other
//! platforms only the `unsupported_platform` rejection is checked.

use ferrous_ci_cd::domain::execution::{
    run_attempt, AttemptRequest, CancellationToken, DiscardOutput, ExecutionOptions, OutputLimits,
};
use ferrous_ci_cd::infrastructure::process::HostProcessRunner;
use std::path::Path;
use std::time::Duration;

fn request(root: &Path, commands: &[&str]) -> AttemptRequest {
    AttemptRequest {
        job: "test-job".into(),
        attempt: 1,
        workspace_root: root.to_path_buf(),
        working_directory: None,
        image: None,
        shell: None,
        commands: commands.iter().map(|c| (*c).to_string()).collect(),
        environment: Vec::new(),
        timeout: Duration::from_secs(30),
        output_limits: OutputLimits::default(),
    }
}

/// A runner with a short grace period so termination tests stay fast.
fn runner() -> HostProcessRunner {
    HostProcessRunner::new()
        .with_kill_grace(Duration::from_millis(300))
        .with_drain_timeout(Duration::from_millis(500))
}

#[cfg(not(unix))]
#[tokio::test]
async fn non_unix_platforms_are_rejected_before_spawning() {
    let workspace = tempfile::tempdir().unwrap();
    let err = run_attempt(
        &runner(),
        &request(workspace.path(), &["echo hi"]),
        ExecutionOptions::default(),
        &CancellationToken::new(),
        &DiscardOutput,
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind(), "unsupported_platform");
}

#[cfg(unix)]
mod unix {
    use super::*;
    use ferrous_ci_cd::domain::execution::{
        AttemptOutcome, AttemptStatus, BoundedOutput, OutputStream, PreflightRejection, StepStatus,
    };
    use std::time::Instant;

    async fn run(
        runner: &HostProcessRunner,
        request: &AttemptRequest,
        cancel: &CancellationToken,
        output: &BoundedOutput,
    ) -> Result<AttemptOutcome, PreflightRejection> {
        run_attempt(runner, request, ExecutionOptions::default(), cancel, output).await
    }

    fn pid_alive(pid: i32) -> bool {
        // SAFETY: signal 0 only checks for existence and permission.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    /// Wait (bounded) until a process is gone; zombies are reaped by init.
    async fn wait_until_dead(pid: i32) -> bool {
        for _ in 0..250 {
            if !pid_alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    async fn read_pid(path: &Path) -> i32 {
        for _ in 0..500 {
            if let Ok(text) = tokio::fs::read_to_string(path).await {
                if let Ok(pid) = text.trim().parse() {
                    return pid;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("pid file {} never appeared", path.display());
    }

    #[tokio::test]
    async fn steps_run_sequentially_in_the_workspace_with_exit_codes() {
        let workspace = tempfile::tempdir().unwrap();
        let output = BoundedOutput::new(OutputLimits::default());
        let mut req = request(
            workspace.path(),
            &[
                "echo first > order.txt",
                "echo second >> order.txt && cat order.txt",
                "echo \"$GREETING $FERROUS_TEST\"",
            ],
        );
        req.environment = vec![
            ("GREETING".into(), "hello".into()),
            ("FERROUS_TEST".into(), "one".into()),
            ("FERROUS_TEST".into(), "two".into()),
        ];
        let outcome = run(&runner(), &req, &CancellationToken::new(), &output)
            .await
            .unwrap();

        assert_eq!(outcome.status, AttemptStatus::Succeeded);
        assert_eq!(outcome.job, "test-job");
        assert_eq!(outcome.steps.len(), 3);
        for (index, step) in outcome.steps.iter().enumerate() {
            assert_eq!(step.index, index);
            assert_eq!(step.command, req.commands[index]);
            assert_eq!(step.status, StepStatus::Succeeded);
            assert_eq!(step.exit_code, Some(0));
            assert_eq!(step.signal, None);
        }
        assert_eq!(output.text(1, OutputStream::Stdout), "first\nsecond\n");
        assert_eq!(
            output.text(2, OutputStream::Stdout),
            "hello two\n",
            "later environment entries win"
        );
        assert_eq!(outcome.steps[1].stdout.bytes, 13);
        assert!(workspace.path().join("order.txt").exists());
    }

    #[tokio::test]
    async fn nonzero_exit_stops_the_following_steps() {
        let workspace = tempfile::tempdir().unwrap();
        let output = BoundedOutput::new(OutputLimits::default());
        let req = request(
            workspace.path(),
            &["echo ok", "echo broken >&2; exit 7", "touch must-not-exist"],
        );
        let outcome = run(&runner(), &req, &CancellationToken::new(), &output)
            .await
            .unwrap();

        assert_eq!(outcome.status, AttemptStatus::Failed);
        let statuses: Vec<_> = outcome.steps.iter().map(|s| s.status).collect();
        assert_eq!(
            statuses,
            [
                StepStatus::Succeeded,
                StepStatus::Failed,
                StepStatus::NotRun
            ]
        );
        assert_eq!(outcome.steps[1].exit_code, Some(7));
        assert_eq!(outcome.first_unsuccessful_step().unwrap().index, 1);
        assert_eq!(output.text(1, OutputStream::Stderr), "broken\n");
        assert!(!workspace.path().join("must-not-exist").exists());
    }

    #[tokio::test]
    async fn a_signal_is_reported_as_failed_with_the_signal() {
        let workspace = tempfile::tempdir().unwrap();
        let req = request(workspace.path(), &["kill -KILL $$"]);
        let outcome = run(
            &runner(),
            &req,
            &CancellationToken::new(),
            &BoundedOutput::new(OutputLimits::default()),
        )
        .await
        .unwrap();
        assert_eq!(outcome.status, AttemptStatus::Failed);
        assert_eq!(outcome.steps[0].exit_code, None);
        assert_eq!(outcome.steps[0].signal, Some(libc::SIGKILL));
    }

    #[tokio::test]
    async fn spawn_failures_are_distinct_from_command_failures() {
        let workspace = tempfile::tempdir().unwrap();
        let missing_shell = HostProcessRunner::new().with_shell("/nonexistent/ferrous-sh");
        let outcome = run(
            &missing_shell,
            &request(workspace.path(), &["true", "true"]),
            &CancellationToken::new(),
            &BoundedOutput::new(OutputLimits::default()),
        )
        .await
        .unwrap();
        assert_eq!(outcome.status, AttemptStatus::Failed);
        assert_eq!(outcome.steps[0].status, StepStatus::SpawnFailed);
        assert!(outcome.steps[0].error.is_some());
        assert_eq!(outcome.steps[0].exit_code, None);
        assert_eq!(outcome.steps[1].status, StepStatus::NotRun);

        // A working directory that does not exist is a spawn failure too.
        let mut req = request(workspace.path(), &["true"]);
        req.working_directory = Some("missing/dir".into());
        let outcome = run(
            &runner(),
            &req,
            &CancellationToken::new(),
            &BoundedOutput::new(OutputLimits::default()),
        )
        .await
        .unwrap();
        assert_eq!(outcome.steps[0].status, StepStatus::SpawnFailed);
    }

    #[tokio::test]
    async fn working_directory_is_joined_to_the_workspace() {
        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(workspace.path().join("sub/dir")).unwrap();
        let output = BoundedOutput::new(OutputLimits::default());
        let mut req = request(workspace.path(), &["pwd -P"]);
        req.working_directory = Some("sub/./dir".into());
        let outcome = run(&runner(), &req, &CancellationToken::new(), &output)
            .await
            .unwrap();
        assert_eq!(outcome.status, AttemptStatus::Succeeded);
        let expected = std::fs::canonicalize(workspace.path().join("sub/dir")).unwrap();
        assert_eq!(
            output.text(0, OutputStream::Stdout).trim_end(),
            expected.to_str().unwrap()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn noisy_output_is_drained_and_bounded_without_blocking_the_runtime() {
        let workspace = tempfile::tempdir().unwrap();
        let limits = OutputLimits {
            head_bytes: 1024,
            tail_bytes: 2048,
        };
        let output = BoundedOutput::new(limits);
        let mut req = request(
            workspace.path(),
            // 4 MiB on each stream, interleaved, far beyond a pipe buffer.
            &["i=0; while [ $i -lt 4 ]; do head -c 1048576 /dev/zero; head -c 1048576 /dev/zero >&2; i=$((i+1)); done; echo END"],
        );
        req.output_limits = limits;

        // A ticker on the same single-threaded runtime must keep running while
        // the step's output is drained.
        let ticks = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let ticker = {
            let ticks = ticks.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    ticks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            })
        };
        let outcome = run(&runner(), &req, &CancellationToken::new(), &output)
            .await
            .unwrap();
        ticker.abort();

        assert_eq!(outcome.status, AttemptStatus::Succeeded);
        let step = &outcome.steps[0];
        assert_eq!(step.stdout.bytes, 4 * 1_048_576 + 4);
        assert!(step.stdout.truncated);
        assert_eq!(step.stdout.dropped_bytes, 4 * 1_048_576 + 4 - 3072);
        assert_eq!(step.stderr.bytes, 4 * 1_048_576);
        assert!(step.stderr.truncated);

        let stdout = output.log(0, OutputStream::Stdout).unwrap();
        assert_eq!(
            stdout.retained_len(),
            3072,
            "memory is bounded by the limits"
        );
        assert_eq!(stdout.summary(), step.stdout);
        assert!(stdout.tail().ends_with(b"END\n"));
        let rendered = output.text(0, OutputStream::Stdout);
        assert!(rendered.contains("bytes of output dropped"));
        assert!(
            ticks.load(std::sync::atomic::Ordering::Relaxed) > 0,
            "the runtime kept running other tasks"
        );
    }

    #[tokio::test]
    async fn timeout_terminates_the_step_and_its_descendants() {
        let workspace = tempfile::tempdir().unwrap();
        let mut req = request(
            workspace.path(),
            &[
                "sleep 30 & echo $! > child.pid; wait",
                "touch must-not-exist",
            ],
        );
        // Long enough for a slow runner to start `sh` and write the pid file
        // before the timeout fires.
        req.timeout = Duration::from_millis(1500);
        let started = Instant::now();
        let outcome = run(
            &runner(),
            &req,
            &CancellationToken::new(),
            &BoundedOutput::new(OutputLimits::default()),
        )
        .await
        .unwrap();

        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(outcome.status, AttemptStatus::TimedOut);
        assert_eq!(outcome.steps[0].status, StepStatus::TimedOut);
        assert_eq!(outcome.steps[0].signal, Some(libc::SIGTERM));
        assert_eq!(outcome.steps[1].status, StepStatus::NotRun);
        let pid = read_pid(&workspace.path().join("child.pid")).await;
        assert!(wait_until_dead(pid).await, "descendant {pid} survived");
        assert!(!workspace.path().join("must-not-exist").exists());
    }

    #[tokio::test]
    async fn the_timeout_is_shared_by_all_steps_of_the_attempt() {
        let workspace = tempfile::tempdir().unwrap();
        // Two short steps fit comfortably in the budget even on a slow
        // runner; the third cannot.
        let mut req = request(workspace.path(), &["sleep 0.2", "sleep 0.2", "sleep 30"]);
        req.timeout = Duration::from_secs(3);
        let outcome = run(
            &runner(),
            &req,
            &CancellationToken::new(),
            &BoundedOutput::new(OutputLimits::default()),
        )
        .await
        .unwrap();
        assert_eq!(outcome.status, AttemptStatus::TimedOut);
        let statuses: Vec<_> = outcome.steps.iter().map(|s| s.status).collect();
        assert_eq!(
            statuses,
            [
                StepStatus::Succeeded,
                StepStatus::Succeeded,
                StepStatus::TimedOut
            ]
        );
        assert!(outcome.duration < Duration::from_secs(10));
        // Durations are measured, not defaulted.
        assert!(outcome.steps[0].duration >= Duration::from_millis(200));
        assert!(outcome.duration >= Duration::from_secs(3));
    }

    #[tokio::test]
    async fn cancellation_terminates_the_step_and_its_descendants() {
        let workspace = tempfile::tempdir().unwrap();
        let req = request(
            workspace.path(),
            &[
                "sleep 30 & echo $! > child.pid; wait",
                "touch must-not-exist",
            ],
        );
        let cancel = CancellationToken::new();
        let pid_file = workspace.path().join("child.pid");
        let canceller = {
            let cancel = cancel.clone();
            let pid_file = pid_file.clone();
            tokio::spawn(async move {
                let pid = read_pid(&pid_file).await;
                cancel.cancel();
                pid
            })
        };
        let started = Instant::now();
        let outcome = run(
            &runner(),
            &req,
            &cancel,
            &BoundedOutput::new(OutputLimits::default()),
        )
        .await
        .unwrap();
        let pid = canceller.await.unwrap();

        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(outcome.status, AttemptStatus::Cancelled);
        assert_eq!(outcome.steps[0].status, StepStatus::Cancelled);
        assert_eq!(outcome.steps[1].status, StepStatus::NotRun);
        assert!(wait_until_dead(pid).await, "descendant {pid} survived");
        assert!(!workspace.path().join("must-not-exist").exists());
    }

    #[tokio::test]
    async fn processes_ignoring_sigterm_are_killed_after_the_grace_period() {
        let workspace = tempfile::tempdir().unwrap();
        // The ignored disposition is inherited by `sleep` across exec.
        let mut req = request(
            workspace.path(),
            &["trap '' TERM; sleep 30 & echo $! > child.pid; wait"],
        );
        // Long enough for `trap` to run before SIGTERM arrives.
        req.timeout = Duration::from_millis(1500);
        let started = Instant::now();
        let outcome = run(
            &runner(),
            &req,
            &CancellationToken::new(),
            &BoundedOutput::new(OutputLimits::default()),
        )
        .await
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(outcome.steps[0].status, StepStatus::TimedOut);
        assert_eq!(outcome.steps[0].signal, Some(libc::SIGKILL));
        let pid = read_pid(&workspace.path().join("child.pid")).await;
        assert!(wait_until_dead(pid).await, "descendant {pid} survived");
    }

    #[tokio::test]
    async fn immediate_cancellation_skips_the_grace_period() {
        let workspace = tempfile::tempdir().unwrap();
        // The pid file is written after `trap`, so cancelling only once it
        // exists guarantees SIGTERM is ignored and only SIGKILL can end it.
        let req = request(
            workspace.path(),
            &["trap '' TERM; echo $$ > ready.pid; sleep 30"],
        );
        let slow = HostProcessRunner::new().with_kill_grace(Duration::from_secs(60));
        let cancel = CancellationToken::new();
        let ready = workspace.path().join("ready.pid");
        let escalate = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                read_pid(&ready).await;
                cancel.cancel();
                tokio::time::sleep(Duration::from_millis(200)).await;
                cancel.cancel_immediately();
            })
        };
        let started = Instant::now();
        let outcome = run(
            &slow,
            &req,
            &cancel,
            &BoundedOutput::new(OutputLimits::default()),
        )
        .await
        .unwrap();
        escalate.await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(outcome.steps[0].status, StepStatus::Cancelled);
        assert_eq!(outcome.steps[0].signal, Some(libc::SIGKILL));
    }

    #[tokio::test]
    async fn background_processes_left_after_a_step_are_cleaned_up() {
        let workspace = tempfile::tempdir().unwrap();
        // The background `sleep` keeps the stdout pipe open; the step must
        // still finish promptly and the straggler must be killed.
        let req = request(workspace.path(), &["sleep 30 & echo $! > child.pid"]);
        let started = Instant::now();
        let outcome = run(
            &runner(),
            &req,
            &CancellationToken::new(),
            &BoundedOutput::new(OutputLimits::default()),
        )
        .await
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(outcome.status, AttemptStatus::Succeeded);
        assert!(outcome.steps[0].output_error.is_none());
        let pid = read_pid(&workspace.path().join("child.pid")).await;
        assert!(wait_until_dead(pid).await, "straggler {pid} survived");
    }

    #[tokio::test]
    async fn image_is_rejected_before_spawning_unless_ignored() {
        let workspace = tempfile::tempdir().unwrap();
        let mut req = request(workspace.path(), &["touch ran"]);
        req.image = Some("rust:1.75".into());
        let err = run(
            &runner(),
            &req,
            &CancellationToken::new(),
            &BoundedOutput::new(OutputLimits::default()),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PreflightRejection::UnsupportedImage { .. }));
        assert_eq!(err.kind(), "unsupported_feature");
        assert!(!workspace.path().join("ran").exists());

        let outcome = run_attempt(
            &runner(),
            &req,
            ExecutionOptions { ignore_image: true },
            &CancellationToken::new(),
            &DiscardOutput,
        )
        .await
        .unwrap();
        assert_eq!(outcome.status, AttemptStatus::Succeeded);
        assert!(workspace.path().join("ran").exists());

        req.commands.clear();
        let err = run_attempt(
            &runner(),
            &req,
            ExecutionOptions { ignore_image: true },
            &CancellationToken::new(),
            &DiscardOutput,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PreflightRejection::ImageOnlyJob { .. }));
    }

    #[tokio::test]
    async fn each_step_sees_its_own_index_and_chunks_carry_their_identity() {
        use ferrous_ci_cd::domain::execution::{OutputChunk, OutputSink, OutputSinkError};
        use std::sync::Mutex;

        /// (job, attempt, step, bytes) of every chunk received.
        type Chunk = (String, u32, usize, Vec<u8>);
        #[derive(Default)]
        struct Recording(Mutex<Vec<Chunk>>);
        #[async_trait::async_trait]
        impl OutputSink for Recording {
            async fn write(&self, chunk: OutputChunk<'_>) -> Result<(), OutputSinkError> {
                self.0.lock().unwrap().push((
                    chunk.job.to_string(),
                    chunk.attempt,
                    chunk.step,
                    chunk.data.to_vec(),
                ));
                Ok(())
            }
        }

        let workspace = tempfile::tempdir().unwrap();
        let mut req = request(
            workspace.path(),
            &["echo \"$FERROUS_STEP\"", "echo \"$FERROUS_STEP\""],
        );
        req.attempt = 2;
        // A caller-supplied value cannot override the reserved variable.
        req.environment = vec![("FERROUS_STEP".into(), "spoofed".into())];
        let sink = Recording::default();
        run_attempt(
            &runner(),
            &req,
            ExecutionOptions::default(),
            &CancellationToken::new(),
            &sink,
        )
        .await
        .unwrap();
        let chunks = sink.0.into_inner().unwrap();
        let per_step: Vec<_> = (0..2)
            .map(|step| {
                chunks
                    .iter()
                    .filter(|c| c.2 == step)
                    .flat_map(|c| c.3.clone())
                    .collect::<Vec<u8>>()
            })
            .collect();
        assert_eq!(per_step, [b"0\n".to_vec(), b"1\n".to_vec()]);
        assert!(chunks.iter().all(|c| c.0 == "test-job" && c.1 == 2));
    }

    #[tokio::test]
    async fn a_slow_sink_still_receives_all_output_after_the_step_exits() {
        use ferrous_ci_cd::domain::execution::{OutputChunk, OutputSink, OutputSinkError};
        use std::sync::atomic::{AtomicU64, Ordering};

        /// Takes 100 ms per chunk: slower than the drain timeout allows for
        /// the pipe contents still buffered when the shell exits.
        #[derive(Default)]
        struct SlowSink(AtomicU64);
        #[async_trait::async_trait]
        impl OutputSink for SlowSink {
            async fn write(&self, chunk: OutputChunk<'_>) -> Result<(), OutputSinkError> {
                tokio::time::sleep(Duration::from_millis(100)).await;
                self.0.fetch_add(chunk.data.len() as u64, Ordering::Relaxed);
                Ok(())
            }
        }

        let workspace = tempfile::tempdir().unwrap();
        let req = request(workspace.path(), &["head -c 131072 /dev/zero"]);
        let sink = SlowSink::default();
        let fast_drain = HostProcessRunner::new().with_drain_timeout(Duration::from_millis(300));
        let outcome = run_attempt(
            &fast_drain,
            &req,
            ExecutionOptions::default(),
            &CancellationToken::new(),
            &sink,
        )
        .await
        .unwrap();
        assert_eq!(outcome.steps[0].output_error, None);
        assert_eq!(outcome.status, AttemptStatus::Succeeded);
        assert_eq!(sink.0.load(Ordering::Relaxed), 131_072);
        assert_eq!(outcome.steps[0].stdout.bytes, 131_072);
    }

    #[tokio::test]
    async fn invalid_environment_is_rejected_before_spawning() {
        let workspace = tempfile::tempdir().unwrap();
        let mut req = request(workspace.path(), &["touch ran"]);
        req.environment = vec![("BAD=NAME".into(), "x".into())];
        let err = run(
            &runner(),
            &req,
            &CancellationToken::new(),
            &BoundedOutput::new(OutputLimits::default()),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PreflightRejection::InvalidEnvironment { .. }));
        assert_eq!(err.kind(), "invalid_value");
        assert!(!workspace.path().join("ran").exists());
    }

    #[tokio::test]
    async fn unsupported_shell_is_rejected_before_spawning() {
        let workspace = tempfile::tempdir().unwrap();
        let mut req = request(workspace.path(), &["touch ran"]);
        req.shell = Some("/bin/bash".into());
        let err = run(
            &runner(),
            &req,
            &CancellationToken::new(),
            &BoundedOutput::new(OutputLimits::default()),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PreflightRejection::UnsupportedShell { .. }));
        assert!(!workspace.path().join("ran").exists());
    }

    #[tokio::test]
    async fn working_directory_escapes_are_rejected_before_spawning() {
        let parent = tempfile::tempdir().unwrap();
        let workspace = parent.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(parent.path().join("outside")).unwrap();
        std::os::unix::fs::symlink(parent.path().join("outside"), workspace.join("link")).unwrap();

        for dir in ["../outside", "/tmp", "link", "link/."] {
            let mut req = request(&workspace, &["touch ran"]);
            req.working_directory = Some(dir.into());
            let err = run(
                &runner(),
                &req,
                &CancellationToken::new(),
                &BoundedOutput::new(OutputLimits::default()),
            )
            .await
            .unwrap_err();
            assert_eq!(
                err,
                PreflightRejection::WorkingDirectoryOutsideWorkspace {
                    job: "test-job".into(),
                    path: dir.into()
                },
                "{dir}"
            );
            assert_eq!(err.kind(), "working_directory_outside_workspace");
        }
        assert!(!parent.path().join("outside/ran").exists());
        assert!(!workspace.join("ran").exists());
    }
}
