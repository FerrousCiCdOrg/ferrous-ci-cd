//! The local run commands (#102, spec 08 "Client contract"), run as the real
//! binary on temporary workspaces with real pipeline files: no server
//! configuration, daemon, container engine or database exists anywhere.
//!
//! Synchronisation uses ready files written by the steps themselves; every
//! wait has a wide bound so slow CI runners do not flake. Host execution is
//! Unix-only (spec 08, D11); on other platforms only the unsupported-platform
//! error is checked.

#![cfg_attr(not(unix), allow(dead_code))]

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Generous bound for anything a slow runner has to do.
const WAIT: Duration = Duration::from_secs(60);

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

    /// A workspace whose default definition is `pipeline`.
    fn with_pipeline(pipeline: &str) -> Self {
        let workspace = Self::new();
        workspace.write(".ferrous/pipeline.yaml", pipeline);
        workspace
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn write(&self, relative: &str, text: &str) {
        let path = self.path(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// The binary in this workspace, with the most verbose logging so that a
    /// log line leaking onto stdout cannot go unnoticed.
    fn cli(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ferrous-ci-cd"));
        command
            .args(args)
            .current_dir(&self.root)
            .env("RUST_LOG", "debug");
        command
    }

    fn output(&self, args: &[&str]) -> Output {
        self.cli(args).output().expect("the binary should start")
    }

    fn spawn(&self, args: &[&str]) -> Child {
        self.cli(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the binary should start")
    }
}

fn code(output: &Output) -> i32 {
    output.status.code().unwrap_or_else(|| {
        panic!(
            "killed by a signal\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// stdout must be exactly one JSON document.
fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is not one JSON document: {error}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            stderr(output)
        )
    })
}

fn wait_for_file(path: &Path) {
    let deadline = Instant::now() + WAIT;
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Wait for `child` to exit, within [`WAIT`].
fn finish(mut child: Child) -> Output {
    let deadline = Instant::now() + WAIT;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("the run did not end within {WAIT:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

/// The run ID printed on stderr before the first job starts.
fn printed_run_id(output: &Output) -> String {
    stderr(output)
        .lines()
        .find_map(|l| l.strip_prefix("run_id="))
        .unwrap_or_else(|| panic!("no run_id= line on stderr:\n{}", stderr(output)))
        .to_string()
}

/// Two stages, a `needs` edge in a parallel stage, and a cleanup job.
const PIPELINE: &str = r#"
version: "1.0"
triggers:
  - type: Manual
stages:
  - name: build
    parallel: true
    jobs:
      - name: compile
        commands:
          - mkdir -p out && cp src.txt out/app.txt
      - name: lint
        needs: [compile]
        commands:
          - test -f out/app.txt
          - echo lint ok
  - name: test
    jobs:
      - name: unit
        commands:
          - grep -q hello out/app.txt
          - echo "unit passed"
"#;

#[cfg(unix)]
#[test]
fn run_executes_a_real_workflow_without_any_server_configuration() {
    let ws = Workspace::with_pipeline(PIPELINE);
    ws.write("src.txt", "hello\n");
    // `--config` defaults to config.yaml, which does not exist here.
    assert!(!ws.path("config.yaml").exists());

    let output = ws.output(&["run"]);
    assert_eq!(code(&output), 0, "stderr:\n{}", stderr(&output));
    assert_eq!(
        std::fs::read_to_string(ws.path("out/app.txt")).unwrap(),
        "hello\n",
        "the commands ran on the host, in the workspace"
    );
    let run_id = printed_run_id(&output);
    let summary = String::from_utf8_lossy(&output.stdout);
    assert!(
        summary.contains(&format!("run {run_id} succeeded")),
        "{summary}"
    );
    assert!(stderr(&output).contains("lint: succeeded"));

    // A second invocation reads the same run from the store.
    let shown = ws.output(&["runs", "show", "latest", "--json"]);
    assert_eq!(code(&shown), 0);
    let result = json(&shown);
    assert_eq!(result["schema"], "ferrous.run-result/v1");
    assert_eq!(result["run_id"], run_id.as_str());
    assert_eq!(result["status"], "succeeded");
    assert_eq!(result["definition"]["path"], ".ferrous/pipeline.yaml");
    assert_eq!(result["source"]["vcs"], "none");
    let jobs: Vec<&str> = result["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|j| j["status"].as_str().unwrap())
        .collect();
    assert_eq!(jobs, ["succeeded"; 3]);
}

#[cfg(unix)]
#[test]
fn a_failing_step_exits_1_with_a_clean_json_result_and_its_logs_are_inspectable() {
    let ws = Workspace::with_pipeline(&PIPELINE.replace(
        "echo \"unit passed\"",
        "echo \"assertion failed\" >&2; exit 3",
    ));
    ws.write("src.txt", "hello\n");

    let output = ws.output(&["run", "--json"]);
    assert_eq!(code(&output), 1, "stderr:\n{}", stderr(&output));
    let result = json(&output);
    let run_id = printed_run_id(&output);
    assert_eq!(result["run_id"], run_id.as_str());
    assert_eq!(result["status"], "failed");
    let failure = &result["failures"][0];
    assert_eq!(failure["job"], "unit");
    assert_eq!(failure["step"], 1);
    assert_eq!(failure["exit_code"], 3);
    assert_eq!(failure["excerpt"]["lines"][0], "assertion failed");
    assert_eq!(result["verdict"]["commit_ready"], false);

    // Logs from another invocation: the failed step is the default.
    let logs = ws.output(&["runs", "logs", &run_id[..8], "unit", "--stream", "stderr"]);
    assert_eq!(code(&logs), 0, "{}", stderr(&logs));
    assert_eq!(String::from_utf8_lossy(&logs.stdout), "assertion failed\n");
    let tail = ws.output(&[
        "runs", "logs", "latest", "lint", "--step", "1", "--tail", "1", "--json",
    ]);
    assert_eq!(code(&tail), 0, "{}", stderr(&tail));
    let slice = json(&tail);
    assert_eq!(slice["schema"], "ferrous.log-slice/v1");
    assert_eq!(slice["data"], "lint ok\n");
    assert_eq!(slice["first_line"], 1);
    assert_eq!(slice["eof"], true);

    // Events with a cursor.
    let page = json(&ws.output(&["runs", "events", "latest", "--json"]));
    assert_eq!(page["schema"], "ferrous.event-page/v1");
    let events = page["events"].as_array().unwrap();
    assert_eq!(events[0]["type"], "run.queued");
    assert_eq!(events.last().unwrap()["type"], "run.finished");
    let cursor = page["next_after"].as_u64().unwrap();
    assert_eq!(cursor, events.len() as u64);
    let rest = json(&ws.output(&[
        "runs",
        "events",
        "latest",
        "--after",
        &(cursor - 1).to_string(),
        "--json",
    ]));
    assert_eq!(rest["events"].as_array().unwrap().len(), 1);

    // A step index out of range is a usage error about the step, not a
    // missing run.
    let no_step = ws.output(&["runs", "logs", "latest", "unit", "--step", "9", "--json"]);
    assert_eq!(code(&no_step), 2, "{}", stderr(&no_step));
    assert_eq!(json(&no_step)["code"], "invalid_argument");
    // A zero-byte limit would make --follow spin without progress.
    let zero = ws.output(&["runs", "logs", "latest", "unit", "--limit", "0", "--follow"]);
    assert_eq!(code(&zero), 2, "{}", stderr(&zero));

    let list = json(&ws.output(&["runs", "list", "--json"]));
    assert_eq!(list["schema"], "ferrous.run-list/v1");
    assert_eq!(list["runs"][0]["run_id"], run_id.as_str());
    assert_eq!(list["runs"][0]["status"], "failed");
}

#[cfg(unix)]
#[test]
fn jsonl_streams_every_event_then_the_result() {
    let ws = Workspace::with_pipeline(PIPELINE);
    ws.write("src.txt", "hello\n");
    let output = ws.output(&["run", "--format", "jsonl"]);
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let lines: Vec<Value> = String::from_utf8(output.stdout.clone())
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
        .collect();
    let (result, events) = lines.split_last().unwrap();
    assert_eq!(result["schema"], "ferrous.run-result/v1");
    assert_eq!(events[0]["type"], "run.queued");
    assert_eq!(events[0]["run_id"], result["run_id"]);
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["schema"], "ferrous.run-event/v1");
        assert_eq!(event["seq"], index as u64 + 1, "no event is missing");
    }
    assert_eq!(events.last().unwrap()["type"], "run.finished");
}

#[cfg(unix)]
#[test]
fn definition_and_argument_errors_have_their_codes_and_spawn_nothing() {
    let ws = Workspace::new();

    let missing = ws.output(&["run", "--json"]);
    assert_eq!(code(&missing), 3);
    let error = json(&missing);
    assert_eq!(error["schema"], "ferrous.error/v1");
    assert_eq!(error["code"], "definition_not_found");
    assert_eq!(error["retryable"], false);

    // An image is rejected without the opt-in, before anything runs.
    ws.write(
        "ci.yaml",
        &PIPELINE.replace(
            "      - name: compile\n",
            "      - name: compile\n        image: rust:1.80\n",
        ),
    );
    ws.write("src.txt", "hello\n");
    let rejected = ws.output(&["run", "ci.yaml", "--json"]);
    assert_eq!(code(&rejected), 3, "{}", stderr(&rejected));
    let error = json(&rejected);
    assert_eq!(error["code"], "invalid_definition");
    assert_eq!(error["diagnostics"][0]["kind"], "unsupported_feature");
    assert_eq!(error["diagnostics"][0]["job"], "compile");
    assert!(!ws.path("out").exists(), "nothing was spawned");
    assert!(
        !ws.path(".ferrous/state/runs").exists(),
        "nothing was recorded"
    );

    let unknown = ws.output(&[
        "run",
        "ci.yaml",
        "--ignore-image",
        "--job",
        "nope",
        "--json",
    ]);
    assert_eq!(code(&unknown), 2);
    let error = json(&unknown);
    assert_eq!(error["code"], "invalid_argument");
    assert!(
        error["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["kind"] == "unknown_job_selected" && d["severity"] == "error"),
        "{error}"
    );

    // With the opt-in the job runs on the host and the image is recorded.
    let ignored = ws.output(&[
        "run",
        "ci.yaml",
        "--ignore-image",
        "--job",
        "lint",
        "--json",
    ]);
    assert_eq!(code(&ignored), 0, "{}", stderr(&ignored));
    let result = json(&ignored);
    assert_eq!(result["partial"], true);
    assert_eq!(result["diagnostics"][0]["kind"], "image_ignored");
    let statuses: Vec<(&str, &str)> = result["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|j| (j["name"].as_str().unwrap(), j["status"].as_str().unwrap()))
        .collect();
    assert_eq!(
        statuses,
        [
            ("compile", "succeeded"),
            ("lint", "succeeded"),
            ("unit", "skipped")
        ]
    );

    let not_found = ws.output(&["runs", "show", "00000000-0000-4000-8000-000000000000"]);
    assert_eq!(code(&not_found), 5);
    let short = ws.output(&["runs", "show", "abc", "--json"]);
    assert_eq!(code(&short), 2);
    assert_eq!(json(&short)["code"], "invalid_argument");
    let usage = ws.output(&["run", "--max-parallel", "0"]);
    assert_eq!(code(&usage), 2);
}

#[cfg(unix)]
#[test]
fn a_second_invocation_cancels_a_running_run_and_a_busy_workspace_is_refused() {
    let ws = Workspace::with_pipeline(
        r#"
version: "1.0"
triggers:
  - type: Manual
stages:
  - name: slow
    jobs:
      - name: wait
        commands:
          - touch ready; sleep 60
      - name: after
        commands:
          - touch should-not-run
"#,
    );
    let child = ws.spawn(&["run", "--json"]);
    wait_for_file(&ws.path("ready"));

    let busy = ws.output(&["run", "--json"]);
    assert_eq!(code(&busy), 6, "{}", stderr(&busy));
    let error = json(&busy);
    assert_eq!(error["code"], "workspace_busy");
    assert_eq!(error["retryable"], true);
    let active = error["run_id"].as_str().unwrap().to_string();

    let running = json(&ws.output(&["runs", "show", "--json"]));
    assert_eq!(running["status"], "running");
    assert_eq!(running["run_id"], active.as_str());

    let cancel = ws.output(&["runs", "cancel", &active, "--json"]);
    assert_eq!(code(&cancel), 0, "{}", stderr(&cancel));
    let reply = json(&cancel);
    assert_eq!(reply["schema"], "ferrous.cancel/v1");
    assert_eq!(reply["requested"], true);

    let output = finish(child);
    assert_eq!(code(&output), 130, "{}", stderr(&output));
    let result = json(&output);
    assert_eq!(result["status"], "cancelled");
    assert_eq!(result["jobs"][0]["status"], "cancelled");
    assert_eq!(result["jobs"][1]["skip_reason"], "run_cancelled");
    assert!(!ws.path("should-not-run").exists());

    // Cancel is idempotent.
    let again = json(&ws.output(&["runs", "cancel", "--json"]));
    assert_eq!(again["requested"], false);
    assert_eq!(again["status"], "cancelled");
}

#[cfg(unix)]
#[test]
fn events_follow_a_live_run_to_its_end() {
    let ws = Workspace::with_pipeline(
        r#"
version: "1.0"
triggers:
  - type: Manual
stages:
  - name: only
    jobs:
      - name: gate
        commands:
          - touch ready; while [ ! -f go ]; do sleep 0.05; done
"#,
    );
    let run = ws.spawn(&["run", "--json"]);
    wait_for_file(&ws.path("ready"));
    let follower = ws.spawn(&["runs", "events", "--follow", "--format", "jsonl"]);
    std::fs::write(ws.path("go"), "").unwrap();
    assert_eq!(code(&finish(run)), 0);
    let followed = finish(follower);
    assert_eq!(code(&followed), 0, "{}", stderr(&followed));
    let types: Vec<String> = String::from_utf8(followed.stdout)
        .unwrap()
        .lines()
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["type"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(types.first().map(String::as_str), Some("run.queued"));
    assert_eq!(types.last().map(String::as_str), Some("run.finished"));
}

#[cfg(unix)]
#[test]
fn logs_follow_waits_for_a_job_that_has_not_started() {
    let ws = Workspace::with_pipeline(
        r#"
version: "1.0"
triggers:
  - type: Manual
stages:
  - name: first
    jobs:
      - name: gate
        commands:
          - touch ready; while [ ! -f go ]; do sleep 0.05; done
  - name: second
    jobs:
      - name: later
        commands:
          - echo later output
"#,
    );
    let run = ws.spawn(&["run", "--json"]);
    wait_for_file(&ws.path("ready"));
    // `later` has not started: the follower waits for it instead of failing.
    let follower = ws.spawn(&["runs", "logs", "latest", "later", "--follow"]);
    std::fs::write(ws.path("go"), "").unwrap();
    assert_eq!(code(&finish(run)), 0);
    let followed = finish(follower);
    assert_eq!(code(&followed), 0, "{}", stderr(&followed));
    assert_eq!(String::from_utf8_lossy(&followed.stdout), "later output\n");
}

/// Whether a process exists (it may be a zombie until reaped).
#[cfg(unix)]
fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(unix)]
fn interrupt(child: &Child) {
    let pid = i32::try_from(child.id()).unwrap();
    // SAFETY: sends SIGINT to the child we spawned.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
}

#[cfg(unix)]
#[test]
fn sigint_cancels_the_run_and_cleans_up_its_processes() {
    let ws = Workspace::with_pipeline(
        r#"
version: "1.0"
triggers:
  - type: Manual
stages:
  - name: only
    jobs:
      - name: server
        commands:
          - sleep 60 & echo $! > child.pid; touch ready; wait
"#,
    );
    let child = ws.spawn(&["run", "--json"]);
    wait_for_file(&ws.path("ready"));
    let grandchild: i32 = std::fs::read_to_string(ws.path("child.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(alive(grandchild));

    interrupt(&child);
    let output = finish(child);
    assert_eq!(code(&output), 130, "{}", stderr(&output));
    let result = json(&output);
    assert_eq!(result["status"], "cancelled");
    assert_eq!(result["jobs"][0]["status"], "cancelled");

    let deadline = Instant::now() + WAIT;
    while alive(grandchild) {
        assert!(
            Instant::now() < deadline,
            "the step's background process {grandchild} survived the cancel"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let shown = json(&ws.output(&["runs", "show", "--json"]));
    assert_eq!(shown["status"], "cancelled");
}

#[cfg(unix)]
#[test]
fn a_second_sigint_kills_without_the_grace_period() {
    // The step ignores SIGTERM (and so do its children), so only SIGKILL
    // ends it: after the 10 s grace period, or at once on a second SIGINT.
    let ws = Workspace::with_pipeline(
        r#"
version: "1.0"
triggers:
  - type: Manual
stages:
  - name: only
    jobs:
      - name: stubborn
        commands:
          - trap '' TERM; touch ready; while true; do sleep 0.05; done
"#,
    );
    let child = ws.spawn(&["run", "--json"]);
    wait_for_file(&ws.path("ready"));
    interrupt(&child);
    // The first SIGINT is recorded before the second is sent.
    let deadline = Instant::now() + WAIT;
    loop {
        let shown = json(&ws.output(&["runs", "show", "--json"]));
        if shown["cancel_requested"] == true {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the first SIGINT was not recorded"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let second = Instant::now();
    interrupt(&child);
    let output = finish(child);
    assert!(
        second.elapsed() < Duration::from_secs(8),
        "the second SIGINT did not skip the 10 s grace period ({:?})",
        second.elapsed()
    );
    assert_eq!(code(&output), 130, "{}", stderr(&output));
    assert_eq!(json(&output)["status"], "cancelled");
}

#[cfg(unix)]
#[test]
fn uncommitted_changes_are_executed_and_part_of_the_source_identity() {
    let ws = Workspace::new();
    let repo = git2::Repository::init(&ws.root).unwrap();
    ws.write(".gitignore", "out/\n");
    ws.write("src.txt", "committed\n");
    ws.write(
        "ci/pipeline.yaml",
        &PIPELINE.replace("grep -q hello", "grep -q uncommitted"),
    );
    let mut index = repo.index().unwrap();
    index
        .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let signature = git2::Signature::now("test", "test@example.invalid").unwrap();
    repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])
        .unwrap();

    ws.write("src.txt", "uncommitted\n");
    // From a subdirectory: the workspace is the top of the working tree.
    std::fs::create_dir_all(ws.path("ci")).unwrap();
    let output = ws
        .cli(&["run", "pipeline.yaml", "--json"])
        .current_dir(ws.path("ci"))
        .output()
        .unwrap();
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    let result = json(&output);
    assert_eq!(result["source"]["vcs"], "git");
    assert_eq!(result["source"]["dirty"], true);
    assert_eq!(result["source"]["changed_during_run"], false);
    assert_eq!(result["definition"]["path"], "ci/pipeline.yaml");
    let first_digest = result["source"]["digest"].as_str().unwrap().to_string();

    ws.write("src.txt", "uncommitted again\n");
    let second = json(
        &ws.cli(&["run", "pipeline.yaml", "--json"])
            .current_dir(ws.path("ci"))
            .output()
            .unwrap(),
    );
    assert_ne!(
        second["source"]["digest"].as_str().unwrap(),
        first_digest,
        "an uncommitted edit changes the source digest"
    );
}

#[cfg(unix)]
#[test]
fn pipeline_validate_reports_json_documents_and_exit_3() {
    let ws = Workspace::new();
    ws.write("ok.yaml", PIPELINE);
    let valid = ws.output(&["pipeline", "validate", "ok.yaml", "--format", "json"]);
    assert_eq!(code(&valid), 0, "{}", stderr(&valid));
    let document = json(&valid);
    assert_eq!(document["schema"], "ferrous.validation/v1");
    assert_eq!(document["valid"], true);
    assert_eq!(document["summary"]["jobs"], 3);
    assert!(document["ir_digest"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));

    ws.write("bad.yaml", "version: \"1.0\"\nstages: []\ntriggers: []\n");
    let invalid = ws.output(&["pipeline", "validate", "bad.yaml", "--format", "json"]);
    assert_eq!(code(&invalid), 3);
    let error = json(&invalid);
    assert_eq!(error["code"], "invalid_definition");
    assert_eq!(error["diagnostics"][0]["kind"], "ir_invalid");
}

#[cfg(not(unix))]
#[test]
fn run_is_refused_with_unsupported_platform() {
    let ws = Workspace::with_pipeline(PIPELINE);
    let output = ws.output(&["run", "--json"]);
    assert_eq!(code(&output), 7, "{}", stderr(&output));
    assert_eq!(json(&output)["code"], "unsupported_platform");
}
