# Local Execution Contract: Identity and Lifecycle

> Part of the [Local Execution Contract](../08-local-execution.md). Run, job, step, workspace, source and definition identity; states, retries, cancellation, ownership and recovery.

## Identity

### Run, job, step and attempt

- **Run ID**: a random UUID (v4), rendered lower-case and hyphenated. It is
  allocated and persisted before any job starts and is the first thing every
  client receives. Commands that take a run ID also accept any unique prefix of
  at least 8 characters and the alias `latest` (the most recently created run in
  the workspace).
- **Job**: identified within a run by its name (names are unique pipeline-wide)
  and `JobKey`.
- **Step**: identified by job name and 0-based index into `commands`. The
  command string is recorded verbatim.
- **Attempt**: 1-based; attempts beyond 1 exist only with `retry`.

### Workspace

The **workspace root** is the top level of the Git working tree that contains
the current directory (a linked worktree is its own workspace), or the current
directory when there is no Git working tree. Every per-workspace rule (one
active run, retention, trust, `latest`) is keyed by its canonical absolute
path. The definition file given to `run` must be inside the workspace root
(otherwise `invalid_argument`). When none is given, the default is whichever
one of `.ferrous/pipeline.yaml`, `.ferrous/pipeline.yml`,
`.ferrous/pipeline.toml` and `.ferrous/pipeline.json` exists under the
workspace root: none is `definition_not_found`, more than one is
`invalid_argument`. Every client resolves it through the same local
composition root (`LocalApplication::load_definition`, #102).

### Source identity

`source` describes exactly what the run executed against:

- `workspace_root`: canonical absolute path of the workspace.
- `vcs`: `git` with `head` (commit SHA or `null` before the first commit) and
  `branch` (or `null`), or `none`.
- `digest`: `sha256:` over the sorted list of `(relative path, file mode,
  sha256 of content)` for every file in the working tree: with Git, every
  tracked file plus every untracked file that is not ignored, as the working
  tree holds it (**uncommitted changes included**); without Git, every regular
  file under the root except those matched by `.gitignore` files, read with
  Git's rules. `.git/` and `.ferrous/state/` are always excluded. Files are
  hashed as streams, never loaded whole. A build that writes non-ignored files
  (for example a `target/` directory with no `.gitignore`) changes the digest
  and makes `changed_during_run` true; that is the intended signal, not an
  error.
  Symbolic links contribute their target string, not the target's content.
- `dirty`: whether the working tree differs from `head` (tracked changes or
  untracked, non-ignored files); always `false` without Git.

The digest is computed when the run starts and again when it finishes. If they
differ, the result records `source.changed_during_run: true` and the run cannot
be commit-ready. A source change is never a reason to stop a run.

### Definition and graph identity

- `definition.path`: the definition file, relative to the workspace root.
- `definition.file_digest`: `sha256:` of the file's bytes.
- `definition.ir_digest`: `sha256:` of the canonical JSON IR (`pipeline emit
  --format json`, without the trailing newline the CLI prints), which spec 07
  guarantees is byte-stable. Two notations of the same pipeline have the same
  `ir_digest`.
- `plan.graph_digest`: `sha256:` of the canonical JSON of the **full** plan
  before job selection: jobs, steps, predecessor sets, conditions, resolved
  timeouts, retries, working directories and declared environments, and the
  options that change what a job does or whether it runs (event, branch,
  `ignore_image`, mode). It excludes `select`, `max_parallel` and reuse, so a
  rerun or a selected run of the same definition on the same source has the
  same `graph_digest` as the full run it is compared with. Two runs with the
  same `graph_digest` were planned from the same graph; the jobs each one
  actually executed are in its `jobs` list.
- `engine`: `{ "name": "ferrous-ci-cd", "version": <crate version>,
  "plan_semantics": 1 }`. `plan_semantics` increments whenever a rule in this
  document changes what a plan or run means.

## Lifecycle

### States

| Run status | Meaning |
|---|---|
| `queued` | Run ID allocated and persisted; the coordinator has not started |
| `running` | The coordinator passed its run-level checks (`run.started`); not every job is terminal. A run whose jobs are all skipped still passes through `running` |
| `succeeded` | Terminal. No job `failed`, `timed_out`, `cancelled` or `error` |
| `failed` | Terminal. At least one job `failed`, `timed_out` or `error` |
| `cancelled` | Terminal. Cancellation was requested and took effect before the run finished otherwise |
| `interrupted` | Terminal. The owning process disappeared before the run finished (see [Recovery](#interruption-and-recovery)) |
| `error` | Terminal. Ferrous itself could not continue (state write failed, runner could not be initialised); not a verdict on the code |

When more than one terminal run status applies, the first in this list wins:
`error`, `interrupted`, `cancelled`, `failed`, `succeeded`. A run that was
cancelled after a job had already failed is therefore `cancelled` (exit 130),
and its `failures` still lists the failed job.

| Job status | Meaning |
|---|---|
| `pending` | Waiting for predecessors |
| `running` | An attempt is executing |
| `succeeded` | Every step exited 0 (in the last attempt) |
| `failed` | A step exited non-zero, was killed by a signal, or could not be spawned |
| `timed_out` | The attempt exceeded the job timeout |
| `cancelled` | Stopped because the run was cancelled |
| `skipped` | Never started; `skip_reason` is `condition_false`, `dependency_failed`, `dependency_blocked`, `not_selected` or `run_cancelled` |
| `blocked` | Refused by policy before spawning; `block_reason` names the rule |
| `interrupted` | Was running when the owner disappeared |
| `error` | Ferrous failed around the job (for example its log could not be written) |

| Step status | Meaning |
|---|---|
| `pending` | Not started yet; a later step of the running attempt |
| `running` | The process is running |
| `succeeded` | Exit code 0 |
| `failed` | Non-zero exit code, or terminated by a signal (`exit_code: null`, `signal` set) |
| `spawn_failed` | The process could not be started (shell missing, working directory missing); `error` holds the OS error |
| `timed_out` | Killed because the job timeout expired |
| `cancelled` | Killed because the run was cancelled |
| `not_run` | An earlier step in the job did not succeed |
| `interrupted` | Was running when the owner disappeared |

An attempt's `status` uses the job status values `running`, `succeeded`,
`failed`, `timed_out`, `cancelled`, `interrupted` and `error`.

Transitions only move forward (`pending → running → terminal`); a terminal state
is never left. The `Run` aggregate enforces this and emits one event per
transition. Clients never set a status: every terminal state is derived from an
actual runner or scheduler outcome.

### Retry and flaky jobs

With `retry: n`, a job that ends `failed` or `timed_out` is run again from its
first step, up to `n` more times. Each attempt is recorded with its own steps
and logs. The job's status is the status of its last attempt. When a step both
timed out (or was cancelled) and had an `output_error`, the output error wins:
the attempt is `error`, not `timed_out`, and is therefore not retried; the step
keeps its own `timed_out` (or `cancelled`) status for attribution. An attempt
whose output is incomplete is not a verdict on the code, and retrying it while a
process that left the step's group may still hold its pipes would not be
reliable. A job that failed
and then succeeded is `succeeded` with `flaky: true`, and the run result lists it
under `flaky_jobs`, so an agent is told the pass was not clean. Spawn failures,
cancellation and policy blocks are never retried.

### Cancellation and timeout

- Cancellation is requested by SIGINT/SIGTERM to the owning CLI process, or by
  any client through the cancel use case, which records a cancel request in the
  run's state (a `cancel` marker file in the run's directory). The owner must
  observe a recorded request within 1 second; it polls every 250 ms. The
  cancel use case recovers a run whose owner is gone instead (it becomes
  `interrupted`).
  Cancel is idempotent; cancelling a terminal run reports its existing terminal
  status and is not an error.
- On cancellation or timeout the runner terminates the step's whole process
  tree: on Unix every step runs in its own process group, which receives
  SIGTERM, then SIGKILL after a 10 second grace period. Pending jobs become
  `skipped` with `run_cancelled`.
- A second SIGINT to the CLI skips the grace period; a third ends the CLI
  without waiting (#102, "Client contract").
- When a step's shell exits (for any reason), every process still in the
  step's process group receives SIGKILL, so a background process started by a
  step (`server &`) never outlives it or holds its output pipes open. A process
  that left the group (for example with `setsid`) is not tracked; if it keeps
  the pipes open, the runner stops reading after a short drain timeout and the
  step's `output_error` says so, which ends the attempt with status `error`.
  Steps are separate processes, so nothing started by one step is available to
  the next. *(#98.)*
- The job timeout is per attempt and shared by the attempt's steps: each step
  gets what is left of it, and a step that would start with no time left is
  `timed_out` without being spawned.

### Ownership and concurrency

- Exactly one process **owns** a run and executes it: the CLI process that
  started it, the MCP server process, or (Optional) a detached CLI worker. The
  owner holds an exclusive OS file lock on the run for its whole life and
  records `{ pid, host, started_at }`.
- The owner takes the run's lock **before** the run is first persisted, so no
  reader ever sees a `queued` run without a held lock and mistakes it for an
  interrupted one.
- At most one non-terminal run exists per workspace. The check and the run
  allocation happen under a short workspace-level lock (`RunLock`), so two
  concurrent starts cannot both pass. Starting another returns the error
  `workspace_busy` with the active run's ID, so the caller can inspect or
  cancel it instead. Two runs on one working tree would race on build
  directories and make both results meaningless.
- An MCP-owned run lives in the MCP server process; if that process exits, the
  run becomes `interrupted` on the next read.
- Any number of clients may read a run concurrently, during and after
  execution. Readers never take the owner's lock.

### Interruption and recovery

When a client opens a non-terminal run whose owner lock is not held, the owner
is gone. The client takes the lock, marks running jobs and steps `interrupted`,
pending jobs `skipped` with `run_cancelled`, the run `interrupted`, and appends
the matching events. Recovery never kills processes by recorded PID, because
PIDs are reused; the result lists the recorded process group IDs under
`possibly_orphaned` so a human can check. An interrupted run is never resumed;
the caller reruns it.

