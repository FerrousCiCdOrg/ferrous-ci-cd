# Local Execution Contract

## Overview

This document is the shared contract for running a pipeline on the developer's
own machine: how a validated pipeline definition becomes an execution plan, how
a run, its jobs and its steps are identified and progress through their
lifecycle, what result, event and error documents every client receives, which
policies apply before a command is spawned, and what a local result does and
does not guarantee about a remote one (the parity contract).

It is written for the leaves that implement local execution: the host runner
(#98), the scheduler (#99), run state (#100), execution policy (#101), the
`run` CLI (#102), the commit-readiness verdict (#103), reruns (#104), and the
MCP and TUI adapters (#105, #106). Those leaves own the implementation; this
document owns the semantics. A leaf that needs different semantics changes this
document in its own PR.

The input is the pipeline intermediate representation (IR), `PipelineConfig`,
specified in [Pipeline Definition](./07-pipeline-definition.md). This contract
does not define a second loader, parser or DSL: every front-end lowers to the
IR, and local execution starts from a `PipelineConfig` that has already passed
`PipelineConfig::validate`.

**Prerequisite.** This contract builds on PR #84, which is merged into
`main`: spec 07, the pipeline-wide graph checks in `PipelineConfig::validate`
(unique job names, known, non-self and non-later-stage `needs`, no cycles), and
`pipeline emit --format json`. No execution leaf may start from a `main` older
than #84; a plan builder that ran on the older `validate` could hang on a cycle
or an unknown `needs`.

### Release classification

Every rule below is marked with one of:

- **Gate**: required for the first local release (#92). A leaf that implements
  the area must implement it.
- **Optional**: may ship in the first release, but the release does not wait for
  it.
- **Deferred**: explicitly out of the first release. Definitions that need it
  are rejected (see [Supported subset](#supported-ir-subset)), never silently
  approximated.

| Area | Classification |
|---|---|
| Execution plan, validation diagnostics, DAG semantics | Gate |
| Host process execution on Linux and macOS | Gate |
| Run/Job/Step lifecycle, result, event and error schemas v1 | Gate |
| Run IDs, persisted runs, inspect / logs / cancel across processes | Gate |
| Source, definition and graph identity; freshness | Gate |
| Trusted-workspace policy, secret redaction, side-effect blocking | Gate |
| Commit-readiness verdict rule | Gate |
| Rerun of selected jobs (#104) | Gate |
| `retry` and flaky reporting | Gate |
| Detached CLI runs (`run --detach`) | Optional |
| Host toolchain probes in the parity record | Optional |
| Host execution on Windows | Deferred (see [Decision D11](#decisions)) |
| Container (`image`) execution | Deferred |
| Caching (`cache`) | Deferred |
| Automatic file watching / watch mode | Deferred |
| Remote runners and agents | Deferred |
| Notifications from local runs | Deferred (never sent locally) |
| Local CD targets and deployment (#94) | Gate for #92, specified by #101/#94 on top of this contract |

### Host execution is not a sandbox

Local runs execute pipeline commands as ordinary child processes of the
invoking user, with that user's full filesystem, network and credential access.
The working-directory and path checks in this document exist to catch
misconfigured definitions before anything starts. **They are not an operating
system sandbox and do not confine what a command does once it runs.** A command
can `cd ..`, read `~/.ssh`, open network connections or modify any file the user
can. Trust decisions ([Execution policy](#execution-policy)) are therefore about
*whether* to run a definition at all, not about limiting it while it runs. No
client, document or output may describe host execution as sandboxed or
isolated.

## Layer mapping

The contract follows [Architecture](./01-architecture.md): the domain owns the
rules and port traits; the application coordinates; infrastructure implements
ports; presentation adapters only call application use cases. Nothing in
`src/domain` imports `src/infrastructure`, Tokio process types, file paths of the
state directory, or any client format.

| Layer | Owns | Owner leaf |
|---|---|---|
| Domain (`src/domain/execution/`, proposed) | `ExecutionPlan` and its builder; plan diagnostics; condition and status rules; `RunId`; the `Run` aggregate with `JobRun` / `StepRun` state machines; run events; environment precedence resolution; commit-readiness rule; source, definition and graph identity value objects; policy decision types | #99 (plan, scheduling rules), #100 (run aggregate, events), #101 (policy types), #103 (verdict rule) |
| Domain ports (traits in `src/domain/execution/ports.rs`, proposed) | `CommandRunner`, `ExecutionObserver` (run transitions from the coordinator; #100 implements it), `RunRepository` (state, events, logs) with its per-run owner handle `RunWriter`, `RunLock` (realized inside `RunRepository::create`, which holds the workspace lock while it checks and allocates), `WorkspaceInspector` (source identity), `SecretSource`, `TrustStore`, `Clock` | Each port is introduced by the leaf that first needs it |
| Application (`src/application/use_cases/local_run.rs`, `src/application/dto/run.rs`, proposed) | Use cases: validate, plan, start, get, list, events-since, log slice, cancel, rerun, verdict; the coordinator that drives the scheduler over the ports; the versioned JSON DTOs below | #99 (coordinator), #100, #102, #103, #104 |
| Infrastructure | `HostProcessRunner` (Tokio, process groups), `FileRunStore` under `.ferrous/state/`, workspace inspector (Git-aware, filesystem fallback), trust and authorization store in the user config directory, environment secret source | #98, #100, #101 |
| Presentation | `ferrous-ci-cd run` and the inspect commands, the TUI, the stdio MCP server; all are adapters that render the same DTOs | #102, #105, #106 |

Port traits live in the domain, like the existing repository interfaces, so that
infrastructure implements domain interfaces only and never depends on the
application layer. They are the "application ports" of #97 in the sense of
ports the application drives; they are placed in the domain because spec 01
already puts repository interfaces there. A port signature uses only domain
types and standard types (no Tokio process or file handle types); for example,
`CommandRunner` takes a step description and returns its outcome plus a stream
of output chunks. Local composition (choosing `HostProcessRunner`,
`FileRunStore` and so on) happens in a local composition root next to
`Application::new`, under the same composition-root exception the architecture
specification already grants; it must not load the server configuration
(`config.yaml`, database, JWT).

The local `Run` is a new aggregate, separate from the server `Build` aggregate
([Domain Model](./02-domain-model.md)). A `Build` carries project, agent and
commit fields that a local run on an uncommitted working tree does not have.
#100 documents a mapping (run → build, run events → `Build*` domain events) for
the day a server executes the same plan; until then the two do not share state.

## Execution plan

### `ExecutionPlan`

The scheduler, runner and every use case that executes something accept only an
`ExecutionPlan`, never a `PipelineConfig`. An `ExecutionPlan` can only be built
by `ExecutionPlan::build(&PipelineConfig, &PlanOptions)`, which:

1. runs `PipelineConfig::validate` and converts a failure into a diagnostic of
   kind `ir_invalid`;
2. applies the local-execution rules below and collects **all** their
   diagnostics instead of stopping at the first;
3. returns `Ok(ExecutionPlan)` only when no diagnostic has severity `error`;
   warnings travel with the plan and are copied into the run result.

The type has no public constructor and no public mutable fields, so unvalidated
IR cannot reach execution by construction. `PlanOptions` carries the local event
(`Manual`), the current branch if known, job selection, explicit opt-ins
(`ignore_image`), and the run mode (`validate` or `deploy`).

A plan contains, for each job: a stable `JobKey` (its index in declaration
order), its name and stage, its steps (one per command), its resolved timeout,
retry count, working directory and declared environment, its condition, and its
**predecessor set**. It also contains one topological order.

The topological order is deterministic: Kahn's algorithm where, among ready
jobs, the one declared first wins. Declaration order is therefore always a
valid serial execution order, and the same IR always yields the same plan and
the same graph digest.

### Dependency semantics

A job's predecessor set is the union of three kinds of edges:

1. **Stage barrier.** Every job in stage *n* has every job of stage *n − 1* as a
   predecessor. Stages are barriers: no job of a later stage starts before
   every job of the earlier stage has reached a terminal state.
2. **Sequential stage.** In a stage without `parallel: true`, each job has the
   job declared immediately before it in the same stage as a predecessor.
3. **`needs`.** Each `needs` entry is a predecessor.

`needs` adds edges; it never removes the implicit ones. In practice `needs`
matters inside a `parallel` stage, where it orders otherwise concurrent jobs;
`needs` on a job of an earlier stage is already implied by the barrier and is
accepted without a diagnostic.

Within a stage without `parallel: true`, a `needs` entry that names a job
declared **later in the same stage** is rejected with
`needs_forward_in_sequential_stage`: the sequential edge already puts that job
after this one, so the definition contradicts itself (it would be a cycle). The
diagnostic tells the author to reorder the jobs or set `parallel: true`.

`PipelineConfig::validate` already rejects unknown, self and later-stage
references and cycles; the plan builder does not repeat those checks but relies
on them.

### Conditions

A stage's `when` applies to each of its jobs; a job with its own `when` must
satisfy both. All fields of one `when` must match (logical AND). Unknown values
are `invalid_value` errors at plan time, even for fields the first release
otherwise supports.

| Field | Value domain | Local semantics |
|---|---|---|
| `when.event` | `Push`, `PullRequest`, `Tag`, `Schedule`, `Manual` (the `Trigger` `type` spellings, case-sensitive) | A local run's event is always `Manual`. Any other value evaluates to false. |
| `when.branch` | A branch name, or a glob where `*` matches any run of characters (including `/`) and `?` one character | Matched against the workspace's current branch. With no branch (detached `HEAD`, no Git) it evaluates to false. |
| `when.status` | `success` (default), `failure`, `always` | Evaluated against the job's upstream outcome, below. |

The **upstream outcome** of a job is `failure` if any of its **transitive**
predecessors (every job it depends on directly or indirectly, through barriers,
sequential edges and `needs`) ended `failed`, `timed_out` or `error`; otherwise
it is `success`. Looking at all ancestors, not only direct predecessors, keeps a
failure visible past a stage that only holds a `failure` or `always` job: in
`build` (fails) → `report` (`status: failure`, succeeds) → `deploy`, `deploy`
is skipped with `dependency_failed`. Then:

- `success`: run on a success outcome; otherwise skip with `dependency_failed`.
- `failure`: run on a failure outcome; otherwise skip with `condition_false`.
- `always`: run on either outcome.

When a stage and its job both set `status`, both must accept the upstream
outcome: a `success` condition that rejects a failure outcome skips the job
with `dependency_failed`, and a `failure` condition that rejects a success
outcome skips it with `condition_false` (so `success` on the stage and
`failure` on the job never runs). A predecessor that was skipped, for any
reason, is not a failure.

A job whose `branch` or `event` condition is false is skipped with
`condition_false`, whatever its upstream outcome. A job with a `blocked`
predecessor (direct or transitive) does not start: it is skipped with
`dependency_blocked`, because whatever it checks after a deployment that never
happened would be meaningless. After a run is cancelled, no
further job starts, including `always` jobs (cleanup-on-cancel is deferred). A
job that ran because of `failure` or `always` does not turn a failed run into a
successful one.

### Scheduling

- A job becomes ready when every predecessor is terminal. Ready jobs start in
  topological order, up to the concurrency limit `max_parallel` (default:
  available parallelism of the host; minimum 1). Steps within a job always run
  sequentially. *(Gate, #99.)*
- A failure does not stop independent work: the run continues until every job
  is terminal, so one run reports every failure it can find. `--fail-fast` is
  Optional; the first release does not offer it (D12).
- Before the first job starts, the coordinator checks the platform and
  resolves the workspace root and every selected job's working directory
  through symbolic links; any rejection refuses the whole run and nothing is
  spawned. The attempt service repeats the checks before each attempt; a
  rejection then (the workspace changed during the run) ends that job with
  status `error` without spawning it.
- The coordinator persists nothing. It reports every transition (run started,
  job started, attempt started and finished, job finished, including skipped
  jobs, run finished) to the `ExecutionObserver` port. An observer error is a
  state error: no further job starts, running jobs are cancelled, and the run
  ends `error`.
- A job's first step that ends in anything other than `succeeded` ends the job;
  remaining steps are `not_run`.

### Job selection

`PlanOptions.select` names jobs to run. The plan then contains the selected jobs
plus all their transitive predecessors that are not reusable
([Reruns](#reruns-and-reuse)); every other job is reported as `skipped` with
reason `not_selected`. A run with any `not_selected` job is **partial** and can
never be commit-ready.

## Supported IR subset

The plan builder decides, field by field, what the first release executes. A
field is either supported, rejected before anything is spawned, or accepted
with a warning because ignoring it cannot change an outcome.

| IR field | First release | Diagnostic |
|---|---|---|
| `version` | Supported (`"1.0"`) | other value: `unsupported_version` error |
| `triggers` | Not used locally; see [Decision D3](#decisions) | none |
| `environment` (pipeline, job) | Supported, see [Environment](#environment) | `FERROUS_*` key: `reserved_env` error; empty key, or a key or value containing `=` (key only) or NUL: `invalid_value` error |
| `notifications` | Never sent from a local run | `ignored_field` warning |
| `stage.parallel`, `stage.when`, `job.when` | Supported | bad value: `invalid_value` error |
| `job.commands` | Supported, one step per command | a command containing NUL: `invalid_value` error |
| `job.needs` | Supported | `needs_forward_in_sequential_stage` error |
| `job.working_directory` | Supported, relative to the workspace root | absolute or escaping path: `working_directory_outside_workspace` error |
| `job.timeout` | Supported, seconds per attempt; default 3600 | `0`: `invalid_value` error |
| `job.retry` | Supported, at most 3 | `> 3`: `invalid_value` error |
| `job.image` | **Rejected** (container execution is Deferred) unless the caller opts in with `ignore_image`, which runs the commands on the host and records the job in the parity record | `unsupported_feature` error, or `image_ignored` warning with the opt-in |
| image-only job (no `commands`) | Rejected, even with `ignore_image` | `unsupported_feature` error |
| `job.cache` | Ignored (caching is Deferred); `cache.policy` must still be `pull`, `push` or `pull-push` | `ignored_field` warning; bad policy: `invalid_value` error |
| `job.artifacts` | Not collected until #58; files stay in the workspace, so later jobs still see them | `ignored_field` warning |

Error diagnostics prevent the plan and therefore every spawn. The CLI exits
with code 3 ([Exit codes](#cli-exit-codes)).

## Diagnostics

Validation and planning return a list of diagnostics, never just the first:

```json
{
  "severity": "error",
  "kind": "needs_forward_in_sequential_stage",
  "message": "Job 'lint' needs 'fmt', which is declared later in the sequential stage 'check'",
  "path": "/stages/1/jobs/0/needs/0",
  "stage": "check",
  "job": "lint"
}
```

- `severity`: `error` or `warning`.
- `kind`: a stable snake_case identifier. Clients branch on `kind`, never on
  `message`. First-release kinds: `ir_invalid`, `unsupported_version`,
  `unsupported_feature`, `invalid_value`, `needs_forward_in_sequential_stage`,
  `working_directory_outside_workspace`, `reserved_env`, `secret_env_conflict`,
  `secret_too_short`, `ignored_field`, `image_ignored`, `unknown_job_selected`.
- `path`: a JSON Pointer (RFC 6901) into the IR as emitted by
  `pipeline emit --format json`, so it is the same whichever notation the author
  used. Omitted when the diagnostic is not about one location.
- `stage`, `job`: names, when applicable.

`ir_invalid` wraps the single message `PipelineConfig::validate` returns today;
its `path` is omitted. Splitting it into the kinds above is a follow-up for the
IR (see [Follow-ups](#follow-ups-for-the-ir)).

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

## Result document

`get run` (CLI `--format json`, MCP `get_run`, the TUI's model) returns one
document. Field order is not significant; unknown fields must be ignored by
clients; additive changes keep the version, breaking ones bump it.

```json
{
  "schema": "ferrous.run-result/v1",
  "run_id": "0f8c1b0e-6c1e-4c4b-9f3a-2a7e0f5d9b11",
  "parent_run_id": null,
  "status": "failed",
  "mode": "validate",
  "partial": false,
  "created_at": "2026-12-15T09:00:00Z",
  "started_at": "2026-12-15T09:00:00Z",
  "finished_at": "2026-12-15T09:01:12Z",
  "duration_ms": 72000,
  "caller": "cli",
  "engine": { "name": "ferrous-ci-cd", "version": "0.1.0", "plan_semantics": 1 },
  "source": {
    "workspace_root": "/home/dev/project",
    "vcs": "git", "head": "ea655e5…", "branch": "main", "dirty": true,
    "digest": "sha256:…", "digest_at_finish": "sha256:…",
    "changed_during_run": false
  },
  "definition": {
    "path": ".ferrous/pipeline.yaml",
    "file_digest": "sha256:…", "ir_digest": "sha256:…"
  },
  "plan": { "graph_digest": "sha256:…", "max_parallel": 8 },
  "diagnostics": [],
  "jobs": [
    {
      "name": "typecheck", "stage": "check", "status": "failed",
      "skip_reason": null, "block_reason": null,
      "flaky": false, "reused_from": null,
      "started_at": "…", "finished_at": "…", "duration_ms": 41000,
      "attempts": [
        {
          "attempt": 1, "status": "failed",
          "steps": [
            {
              "index": 0, "command": "cargo check --all-targets",
              "status": "failed", "exit_code": 101, "signal": null,
              "started_at": "…", "finished_at": "…", "duration_ms": 41000,
              "logs": {
                "stdout": { "bytes": 1200, "truncated": false, "dropped_bytes": 0 },
                "stderr": { "bytes": 9800, "truncated": false, "dropped_bytes": 0 }
              }
            }
          ]
        }
      ]
    }
  ],
  "failures": [
    {
      "job": "typecheck", "attempt": 1, "step": 0,
      "command": "cargo check --all-targets",
      "status": "failed", "exit_code": 101,
      "excerpt": { "stream": "stderr", "from_line": 212, "lines": ["error[E0308]: mismatched types", "…"] }
    }
  ],
  "flaky_jobs": [],
  "parity": { "…": "see Parity contract" },
  "verdict": {
    "commit_ready": false,
    "reasons": ["job_failed:typecheck"]
  },
  "possibly_orphaned": []
}
```

- `failures` is the failure attribution: for each job that ended `failed`,
  `timed_out`, `cancelled` or `interrupted` with a step that did not succeed,
  that first step of its last attempt, its command, status, exit code or
  signal, and a log excerpt. Skipped and blocked jobs have no step and are not
  listed; they appear in `jobs` and in the verdict reasons. The excerpt is the last 50 lines of that step's stderr (stdout if
  stderr is empty), at most 8 KiB, redacted. Agents read `failures` instead of
  logs.
- `verdict` follows [Commit readiness](#commit-readiness).
- Timestamps are RFC 3339 UTC; durations are integer milliseconds.

## Event stream

Every state transition appends one event to the run's ordered event log.
Clients (TUI, MCP, `run --format jsonl`) read events from a cursor:

```json
{
  "schema": "ferrous.run-event/v1",
  "run_id": "0f8c1b0e-…",
  "seq": 17,
  "at": "2026-12-15T09:00:31Z",
  "type": "step.finished",
  "data": { "job": "typecheck", "attempt": 1, "step": 0, "status": "failed", "exit_code": 101, "duration_ms": 41000 }
}
```

- `seq` starts at 1 and increases by exactly 1 per event within a run. "Events
  after `seq` N" is the cursor; a client that saw N resumes with N and misses
  nothing. Ordering is total within a run, unlike the best-effort ordering of
  server domain events in [Events](./05-events.md).
- First-release types: `run.queued`, `run.started`, `run.cancel_requested`
  (at most once per run; repeated cancel requests append nothing),
  `run.finished` (carries the terminal status and verdict), `run.interrupted`,
  `job.started`, `job.finished` (status, `skip_reason`/`block_reason`, flaky),
  `job.skipped`, `job.blocked`, `attempt.started`, `step.started`,
  `step.finished`, `diagnostic` (warnings attached to the run). Recovery
  ([Interruption](#interruption-and-recovery)) appends `step.finished` and
  `job.finished` with status `interrupted` for whatever was running,
  `job.skipped` (`run_cancelled`) for pending jobs, then `run.interrupted`;
  `run.interrupted` is the run's last event.
- A job that never started ends with `job.skipped` or `job.blocked`; a job
  that started ends with `job.finished`. Every step of an attempt ends with
  one `step.finished`, including steps that were never spawned (`not_run`,
  or `timed_out` with no time left); `step.started` is appended once the
  step's process exists. A step's `step.finished` always precedes the next
  step's `step.started`. The runner reports both through the `OutputSink`
  step hooks (`step_started` after the spawn, with the process group ID;
  `step_finished` from `run_attempt` once the step's output is complete), so
  they are recorded live rather than when the attempt ends. *(#100.)*
- When the final state write fails, the run ends `error`
  ([Persistence](#persistence)); if the failed write was the snapshot after
  `run.finished` had been appended, a second `run.finished` with status
  `error` follows it. The last `run.finished` is the run's outcome.
- The number of events in a run is bounded by the plan (a fixed number per
  run, job, attempt and step, plus the plan's warnings). A non-following read
  returns at most `limit` events (default and maximum 1000) and the `seq` to
  resume from, so an MCP reply stays bounded.
- Log output is not carried in events. Events point at logs through the step
  identity, and logs are read separately.

## Logs

- Each step stores stdout and stderr separately. Output is redacted
  ([Secrets](#secrets-and-redaction)) before it is written anywhere.
- Storage per stream is bounded: by default the first 1 MiB and the last 7 MiB
  are kept; the middle is dropped and recorded as `truncated: true` and
  `dropped_bytes`. The runner drains both pipes continuously so that a chatty
  child is never stalled by a full pipe waiting on Ferrous, capture never
  blocks a Tokio runtime thread, and memory use per stream is bounded by the
  cap, not by the output size.
- A **log slice** request names `(run, job, attempt, step, stream)` and either a
  byte range (`offset`, `limit`, at most 1 MiB) or `tail_lines` (at most 1000
  lines and at most 1 MiB). The reply carries the data, `next_offset`, and
  `eof` (the step has finished and every stored byte was returned), so a client
  can follow a live step. Offsets count bytes of the stream as the step wrote
  it (after redaction), not of the stored file: a request that starts inside a
  dropped middle returns no data, `dropped: true` and a `next_offset` at the
  first retained byte after the gap.
- A `tail_lines` reply also carries `first_line`, the 1-based number of its
  first line within the **stored** stream (lines in a dropped middle are not
  counted). The failure excerpt's `from_line` uses the same numbering.
- Storage: each stream is stored as segment files named by their stream
  offset; the head segment is never deleted, a tail segment is deleted once it
  lies entirely before the last `tail_bytes`, and the newest segment is always
  kept, so a reader derives the stream's total and the retained window from
  the file names alone and takes no lock. Disk use per stream stays below
  head + tail + one segment (at most 1 MiB): 9 MiB with the defaults.
- Retention: the newest 50 runs per workspace are kept by default; older runs
  are pruned when a new run is created. Pruning never removes a non-terminal
  run. Disk use is therefore bounded by runs × steps × attempts × 2 streams ×
  9 MiB; a size-based limit on `.ferrous/state/` is Optional (#100, not
  implemented).

## Error document

Every failed request, in every client, is reported as:

```json
{
  "schema": "ferrous.error/v1",
  "code": "invalid_definition",
  "message": "The pipeline definition has 2 errors",
  "run_id": null,
  "diagnostics": [ { "severity": "error", "kind": "unsupported_feature", "…": "…" } ],
  "retryable": false
}
```

First-release codes: `invalid_argument` (a bad request field or option, such
as an unknown `--job` name, reported with diagnostic `unknown_job_selected`, a
definition file outside the workspace, or a log slice limit above its
maximum), `invalid_definition`,
`definition_not_found`, `untrusted_definition`, `unauthorized_side_effect`,
`workspace_busy` (also: a rerun of a non-terminal parent), `run_not_found`,
`ambiguous_run_id`, `unsupported_platform`, `state_io`, `internal`. A run that executed and failed is **not** an error: it is a result
document with `status: failed`.

- A plan whose only errors are `unknown_job_selected` is `invalid_argument`;
  any other plan error is `invalid_definition`. Both carry every diagnostic.
- A workspace that cannot be read or resolved (the source identity cannot be
  computed, or the root vanished between allocation and the first job,
  `WorkspaceUnavailable`) is `state_io`, like a failed state write: it is a
  filesystem failure around the run, not a verdict on the definition (#102).
- `retryable` is true only for `workspace_busy`.

## Client contract

CLI, TUI and stdio MCP are adapters over the same application use cases and the
same documents. None of them implements execution, scheduling, status
derivation, redaction or policy.

| Use case | CLI (#102) | MCP tool (#105) | Blocking |
|---|---|---|---|
| Validate | `pipeline validate <file> [--format human\|json]` | `validate_workflow` | Returns diagnostics |
| Start | `run [<file>] [--job <name>]… [--max-parallel N] [--ignore-image] [--format human\|json\|jsonl]` | `start_run` | CLI: foreground, prints the run ID first; MCP: returns `{ run_id }` immediately |
| Get | `runs show [<run>]` | `get_run` | No |
| List | `runs list` | `list_runs` | No |
| Events | `runs events [<run>] [--after <seq>] [--limit N] [--follow] [--format human\|json\|jsonl]` | `get_events` | Only with `--follow` |
| Logs | `runs logs <run> <job> [--attempt N] [--step N] [--stream stdout\|stderr] [--tail N \| --offset B --limit B] [--follow]` | `get_job_log` | Only with `--follow` |
| Cancel | `runs cancel [<run>]` | `cancel_run` | Returns once the request is recorded |
| Rerun | `rerun <run> [--job <name>]…` (default: failed jobs) | `rerun_job` | As Start |
| Verdict | `verdict [<run>]` | `get_verdict` | No; recomputes freshness |

The CLI commands above are implemented by #102 (`src/presentation/cli/local.rs`
over the local composition root `src/application/local.rs`); rerun and verdict
are #104's and #103's. A `<run>` in brackets defaults to `latest`. Every
command accepts `--json` as a shorthand for `--format json`. The local
commands are dispatched before, and never read, the server configuration.

- `runs logs` defaults to the job's last attempt and, within it, to the first
  step that did not succeed, else the last step that ran; `--stream` defaults
  to `stdout` and the range to the first 1 MiB. Human output is the raw
  (redacted) bytes. A `--step` the attempt does not have and a `--limit` of
  0 are `invalid_argument`. With `--follow`, a job that has not started yet
  is waited for while the run is not terminal.
- `runs events --follow` resolves `latest` once and ends after the run is
  terminal (a run whose owner is gone is recovered as `interrupted`, which
  ends the follow too). `--follow` with `--format json` is `invalid_argument`.
- `run` with `--format human` prints progress (one line per event) on stderr
  and a summary on stdout; with `json` and `jsonl` the run ID line is still on
  stderr. SIGINT and SIGTERM cancel the run gracefully; a second one cancels
  immediately (no grace period); a third one ends the CLI at once with exit
  130 without waiting for the run, which the next reader recovers as
  `interrupted`.

The inspect commands' JSON replies, other than the result and event
documents, are versioned like them (additive changes keep the version):

| Command | Document | Fields |
|---|---|---|
| `runs list` | `ferrous.run-list/v1` | `runs`: `run_id`, `parent_run_id`, `status`, `partial`, `created_at`, `duration_ms`, `definition` (path), `commit_ready` (run-time verdict, `null` until finished); newest first |
| `runs events` (no `--follow`) | `ferrous.event-page/v1` | `run_id`, `events` (`ferrous.run-event/v1`), `next_after` |
| `runs logs` | `ferrous.log-slice/v1` (one per read; one per line with `--follow`) | `run_id`, `job`, `attempt`, `step`, `stream`, `data` (lossy UTF-8), `offset`, `next_offset`, `eof`, `dropped`, `total_bytes`, `first_line` |
| `runs cancel` | `ferrous.cancel/v1` | `run_id`, `status` (when handled), `requested` (false for a terminal run) |
| `pipeline validate` | `ferrous.validation/v1` | `valid: true`, `path`, `file_digest`, `ir_digest`, `summary` (`version`, `stages`, `jobs`, `triggers`), `diagnostics`; an invalid definition is a `ferrous.error/v1` document |

- With `--format json`, stdout holds exactly one result (or error) document and
  nothing else; with `jsonl`, one event per line followed by the result
  document. Human-readable progress, logs and diagnostics go to stderr.
- In every format, the run ID is printed on stderr (`run_id=<uuid>`) before the
  first job starts, so another client can attach while the run is in
  progress; with `jsonl` the first event, `run.queued`, also carries it.

### CLI exit codes

| Code | Meaning |
|---|---|
| 0 | `run` / `rerun`: the run finished `succeeded`. Other commands: the request succeeded, whatever the inspected run's status |
| 1 | `run` / `rerun`: the run finished `failed` |
| 2 | Command-line usage error (`invalid_argument`) |
| 3 | Invalid or missing definition (`invalid_definition`, `definition_not_found`) |
| 4 | Refused by policy (`untrusted_definition`, `unauthorized_side_effect`) |
| 5 | Run not found or ambiguous |
| 6 | Conflict (`workspace_busy`) |
| 7 | Ferrous error: `state_io`, `internal`, `unsupported_platform`, run status `error` or `interrupted` |
| 130 | The run finished `cancelled` |

`verdict` exits 0 only when `commit_ready` is true and 1 when the verdict was
computed and is not commit-ready, so a Git hook can call it directly; a request
that fails (no run, state error) uses the codes above.

`pipeline validate` exits 3 on an invalid or missing definition, in every
format (#102; it exited 1 before).

## Reruns and reuse

A rerun is a new run with its own ID and `parent_run_id`. The parent must be
terminal. By default it selects the parent's jobs that did not succeed, plus
every job downstream of them. Every other job of the parent that `succeeded`
(upstream jobs and independent siblings alike) is **reused** — copied into the
new result with `reused_from` naming the parent run — but only if the parent's
`source.digest`, `definition.ir_digest` and `plan.graph_digest` all equal the
new run's. A reused job is not `not_selected`, so a default rerun whose
unselected jobs were all reused is not partial.

If any of the three digests differs (the usual case after editing code),
nothing is reused and a default rerun runs the full plan, so it can still be
commit-ready. With an explicit `--job` selection and nothing reusable, the
rerun is a selected run and is partial. A reused result is never carried across
a source change. (#104 owns the implementation.)

## Commit readiness

`verdict.commit_ready` is true only when all of these hold; otherwise
`verdict.reasons` lists every one that fails, using the stable reason codes in
brackets (`<job>` is a job name). Clients branch on the part before `:`.

- the run status is `succeeded` [`run_status:<status>`];
- no job failed [`job_failed:<job>` for each job that ended `failed`,
  `timed_out` or `error`];
- the run is not `partial` [`partial`], and every reused job meets the reuse
  rule [`reuse_mismatch:<job>`];
- no job is `skipped` with `dependency_failed` or `run_cancelled`
  [`job_skipped:<job>`];
- no job is `blocked` for a reason other than `side_effects_disabled` in
  `validate` mode [`job_blocked:<job>`]; jobs blocked for that reason, and jobs
  skipped with `dependency_blocked` behind them, do not count;
- `source.changed_during_run` is false [`source_changed_during_run`];
- when the verdict is requested after the run, the workspace's current source
  digest and definition `ir_digest` still equal the run's [`stale_source`,
  `stale_definition`].

Every job in the plan whose conditions evaluate true is required. The IR has no
optional-job marker yet; see [Follow-ups](#follow-ups-for-the-ir). (#103 owns
the implementation.)

## Environment

A step's environment is built in this order, later entries overriding earlier
ones:

1. The environment of the process that owns the run (inherited host
   environment).
2. Ferrous defaults: `CI=true`.
3. Pipeline `environment`.
4. Job `environment`.
5. Secrets granted to the job by policy ([Secrets](#secrets-and-redaction)).
6. Reserved variables, which nothing can override: `FERROUS_LOCAL=true`,
   `FERROUS_RUN_ID`, `FERROUS_JOB`, `FERROUS_STEP`, `FERROUS_ATTEMPT`,
   `FERROUS_WORKSPACE`.

A definition that sets a `FERROUS_*` key is rejected (`reserved_env`); a
secret whose name is also set in levels 3–4 is rejected
(`secret_env_conflict`). Values are passed literally; Ferrous does no `${…}`
interpolation, although the shell may.

## Shells and supported platforms

- Each step runs as `/bin/sh -c '<command>'` with stdin connected to
  `/dev/null` and no terminal. Steps are separate processes: a `cd` or `export`
  in one step does not affect the next. A missing shell is `spawn_failed`.
- The working directory is the workspace root joined with
  `job.working_directory`. The plan rejects absolute paths and paths that leave
  the root lexically (`..`), using the same rule the runner applies; before spawning, the runner resolves the path and
  rejects it if it resolves outside the root through a symbolic link. A
  directory that does not exist is not a preflight rejection: the job's first
  step ends `spawn_failed` with the OS error (see step statuses). This is a
  configuration check, not confinement.
- First-release platforms: Linux and macOS (Gate). On other platforms `run`
  fails with `unsupported_platform` before anything is spawned. The IR has no
  `shell` field, so the plan has no shell to check and every step uses the
  runner's shell; selecting a shell is a follow-up.

## Execution policy

The application layer evaluates policy before the scheduler spawns anything,
identically for every client (#101 owns the details and storage).

- **Caller and mode.** Every run records `caller` (`cli`, `tui`, `mcp`) and
  `mode`. `validate` is the default mode.
- **Trusted definitions.** A run started through MCP requires a trust record for
  the pair (canonical workspace root, `definition.ir_digest`), created by a
  human with a CLI command (for example `ferrous-ci-cd trust`). Records are
  stored in the user's configuration directory, never in the workspace, so a
  repository cannot trust itself. Changing the definition changes the digest
  and requires new trust. A CLI or TUI invocation is itself the user's decision
  to run the definition and needs no record. Without a record, MCP `start_run`
  fails with `untrusted_definition`. A trust record covers the definition's
  command strings, not the workspace sources those commands compile or test
  (see [D13](#decisions)); it is not a sandbox either.
- **Side effects.** In `validate` mode, jobs that deploy, publish or notify are
  `blocked` with `block_reason: side_effects_disabled`. Notifications are never
  sent by a local run in any mode. `deploy` mode requires an authorization record
  scoped to the workspace, `definition.ir_digest`, `source.digest` and the target;
  a change to any of them invalidates it (`unauthorized_side_effect`). The IR
  cannot yet mark a job as side-effecting; until it can, no job is classified as
  one, which is recorded in every result as the parity note
  `side_effects_unclassified`. #101 must add the marker before local CD ships.
- **Audit.** The persisted run (caller, mode, policy decisions, commands, exit
  codes) is the audit record.

### Secrets and redaction

- Secrets reach a step only through the `SecretSource` port, by name, as granted
  by policy. Their values never appear in result, event or error documents, in
  persisted logs, or in MCP replies.
- A secret value shorter than 4 bytes is never granted: the run is refused
  before anything is spawned with diagnostic `secret_too_short`, because it
  could not be redacted without destroying ordinary output.
- Before output is persisted or returned, every occurrence of a granted secret
  value is replaced with `***`. Redaction happens in the
  application layer, before any storage adapter sees the bytes: the
  `CommandRunner` port hands output chunks to the application, which redacts
  them and only then passes them to `RunRepository`.
- The inherited host environment (level 1) is the user's own; Ferrous does not
  treat it as secret and does not redact it. The parity record stores the
  *names* of inherited variables and one aggregate digest only, never values.
  A command that prints an inherited value (for example `env`) puts it in the
  step log, and the log is readable by every client of the workspace, including
  MCP `get_job_log`. Users who expose runs to an MCP client should not keep
  credentials in the environment the MCP server inherits.
- Redaction runs on the byte stream: a secret split across two output chunks
  must still be replaced, so the redactor keeps at most (longest secret − 1)
  bytes of carry-over per stream.

## Parity contract

What a local result guarantees about the same definition run elsewhere by the
same engine:

| Guaranteed, within the supported subset | Not guaranteed, but recorded | Not guaranteed, not recorded |
|---|---|---|
| The same IR (`ir_digest`) produced the same plan (`graph_digest`) | OS, architecture, kernel/OS version | Network reachability and remote services |
| The same jobs, steps and command strings, in an order allowed by the same predecessor sets | The names of inherited environment variables, and a digest of the full environment | Files outside the workspace (toolchain installs, `~/.cargo`, caches) |
| The same environment precedence and condition evaluation | The shell path and engine version | Timing, load and concurrency races |
| The same status derivation, retry and verdict rules | Fields ignored or opted out of (`image_ignored`, `ignored_field`), per job | Secret values, and values of inherited variables |
| A rejected definition is rejected everywhere | Optional toolchain probes (for example `rustc --version`), when enabled | Container image contents |

`result.parity` is:

```json
{
  "engine": { "name": "ferrous-ci-cd", "version": "0.1.0", "plan_semantics": 1 },
  "host": { "os": "macos", "arch": "aarch64", "os_version": "15.2", "shell": "/bin/sh" },
  "environment": { "inherited_names": ["HOME", "PATH", "…"], "digest": "sha256:…" },
  "ignored": [ { "job": "unit-test", "field": "image", "value": "rust:1.75" } ],
  "notes": ["side_effects_unclassified"],
  "probes": []
}
```

`environment.digest` is one `sha256:` over the sorted `(name, value)` pairs of
precedence levels 1–4 ([Environment](#environment)) as a whole. It never
covers granted secrets (level 5) or the per-run reserved variables (level 6),
which would make every run differ, and it is never computed per variable: a
per-variable hash of a short token can be reversed by guessing. Only the
digest and the names leave the process; no value of an inherited variable is
stored in the parity record.

A definition outside the supported subset is rejected, so the guarantees hold
for every plan that exists. Comparing two runs (`compare_runs`, Optional) means
comparing these blocks: equal `graph_digest` with differing `host` or
`environment` explains a local-green / remote-red result without exposing a
secret. Remote runners are Deferred; when one exists it must fill the same block.

## Persistence

Run state is stored without any service (#100):

- Location: `<workspace>/.ferrous/state/`, which Ferrous creates with its own
  `.gitignore` containing `*`. It is excluded from the source digest.
  `.ferrous/` itself may hold committed definitions (spec 07 uses
  `.ferrous/pipeline.json`).
- Format: one directory per run holding the latest result snapshot (written to
  a temporary file and atomically renamed), an append-only JSON Lines event
  log, the cancel request marker, the owner lock, and the step logs. A reader
  that finds a torn last event line ignores it; the owner rewrites it on
  recovery.
- Disk errors are returned with context (`state_io`) and end the run with status
  `error`; they are never swallowed.

### File layout and durability (#100)

```text
.ferrous/state/
  .gitignore           "*"
  workspace.lock       the workspace-level RunLock (held only while a run is allocated)
  runs/<run-id>/
    owner.lock         the owner's exclusive OS lock; content: { pid, host, started_at }
    run.json           the ferrous.run-result/v1 snapshot
    events.jsonl       ferrous.run-event/v1, one per line
    cancel             cancel request marker
    logs/<job-key>-<attempt>-<step>/{stdout,stderr}.<offset>
```

- Locks are OS file locks (`flock` on Unix, `LockFileEx` on Windows), which
  the kernel releases when the owner dies. A reader probes the owner lock of a
  non-terminal run (taking it for an instant if it is free) and never holds it;
  terminal runs are read without probing.
- `run.json` is always replaced through a temporary file and an atomic rename,
  so no reader sees a partial snapshot. A **terminal** snapshot, the cancel
  marker and `.gitignore` are also durable (file `fsync` before the rename,
  directory `fsync` after it). Intermediate snapshots are not synced: a process
  crash, the case recovery handles, loses nothing that reached the page cache,
  and an `fsync` per transition stalls output capture on slow disks
  (`F_FULLFSYNC` on macOS). After a power loss, a snapshot that cannot be
  parsed is reported as `state_io` for that run and skipped when listing.
- An event batch is appended with one write; on failure the file is truncated
  back to its previous length, so a retry continues a clean log. If that
  truncation fails too, the writer appends nothing more and the run ends as
  under "A failed final write". The events file is synced when the owner
  releases the run. Recovery keeps the events up to the last line that parses
  and continues the `seq` sequence and drops the rest (a torn last line, or a
  damaged tail after a power loss), so a damaged log never blocks the
  workspace.
- Snapshot writes of one owner are serialized, and none is accepted after the
  owner released the run, so the final snapshot is never replaced by an
  earlier one.
- Log segments are opened for each write and closed again (no descriptor is
  held per step); a write that fails is truncated back like an event batch.
- On Unix, `.ferrous/state/` is created with mode `0700`.
- A run refused by the run-level checks (platform, workspace root, working
  directories) after it was queued is recorded `error` with the reason;
  nothing was spawned.
- **A failed final write.** The recorder appends `run.finished` and then saves
  the terminal snapshot. If either fails, the observer error makes the
  coordinator end the run `error`, and the owner persists status `error` once
  more (allowed over a terminal status it could not persist, since `error`
  has the highest precedence). If that write fails too, the owner releases
  the lock and returns `state_io`; the next reader recovers the run as
  `interrupted`.
- Redaction ([Secrets](#secrets-and-redaction)) is applied by the application
  before anything reaches the store: output by a streaming redactor per
  stream, documents and events on their free-text fields only (`command`,
  `commands`, `error`, `output_error`, `message`, excerpt `lines`), so a secret
  that happens to equal a status name cannot corrupt a document. Documents
  returned to the starting client are redacted the same way.

## Decisions

Each decision records the question from the PR #84 review or #97 and the reason.

- **D1 — Stage order and `needs`.** Stages are barriers, sequential stages chain
  their jobs, and `needs` only adds edges. *Reason:* spec 07 already says
  stages run in order and sequential stages run in order; making declaration
  order always a valid serial order keeps every reading of a definition true.
  A GitLab-style "`needs` overrides stages" mode can be added later as an
  explicit opt-in.
- **D2 — Forward `needs` in a sequential stage.** Rejected
  (`needs_forward_in_sequential_stage`). *Reason:* it contradicts the implicit
  sequential edge; accepting it would mean silently letting `needs` reorder a
  stage the author declared sequential.
- **D3 — Triggers for local runs.** A local run has the implicit event `Manual`
  and does not need a `Manual` trigger in the definition; `triggers` are ignored
  locally. `PipelineConfig::validate` still requires at least one trigger.
  *Reason:* triggers describe which remote events start a pipeline; requiring a
  local-only edit to a definition would break the "same definition" promise.
- **D4 — `when` value domains.** `event` uses the `Trigger` `type` spellings,
  `status` is `success | failure | always`, `cache.policy` is
  `pull | push | pull-push`; anything else is an error at plan time. *Reason:*
  reuse the IR's own vocabulary and reject typos before a run instead of
  silently evaluating them to false.
- **D5 — Unsupported fields.** `image` is rejected (opt-in `ignore_image`
  recorded in parity), `cache` and `artifacts` are ignored with warnings,
  `retry` and `timeout` are supported, `notifications` are never sent. *Reason:*
  a field is rejected exactly when ignoring it could change what runs or
  whether it passes.
- **D6 — `ExecutionPlan`.** Execution accepts only a plan built through a
  validating constructor, with a deterministic topological order. *Reason:*
  unvalidated IR cannot reach the runner by construction, and the same IR gives
  the same graph digest.
- **D7 — Diagnostics.** All plan errors are collected, each with a stable
  `kind`, JSON Pointer `path`, stage and job. *Reason:* an agent fixes several
  mistakes per edit instead of one per round trip.
- **D8 — Versioned documents.** Results, events and errors carry
  `schema: ferrous.<name>/v1`; additive changes keep the version. *Reason:* CLI,
  TUI and MCP clients evolve independently of the engine.
- **D9 — Run IDs and ownership.** Random UUIDs allocated before the first job;
  one owning process per run; one active run per workspace. *Reason:* IDs must
  exist before completion for nonblocking clients; two runs on one working tree
  corrupt each other's results.
- **D10 — Persistence.** Atomic files under `.ferrous/state/` rather than SQLite.
  *Reason:* the event log is append-only and the snapshot is one document;
  files need no schema migration and are readable by any client and by a human.
  #100 may switch to SQLite through a change to this document if concurrent
  access proves it necessary.
- **D11 — Platforms and shell.** Linux and macOS with `/bin/sh -c`; Windows is
  Deferred. *Reason:* process-group cancellation and `sh` semantics are the
  same on both; Windows needs Job Objects and a shell decision that the IR
  cannot express yet.
- **D12 — No fail-fast by default; steps are separate processes.** The first
  release has no fail-fast mode at all. *Reason:* one
  run should report every failure, and per-step processes give exact failure
  attribution.
- **D13 — Trust.** MCP runs need a human-created trust record bound to the
  definition digest; CLI/TUI runs do not. *Reason:* an MCP client must not be
  able to choose which commands run by editing the definition; a CLI caller
  already has a shell. The record fixes the command strings only: it does not
  cover the source those commands build and test, so an MCP client that can
  edit the workspace can still run its own code through a trusted
  `cargo test`. Trust limits what an agent can start by itself, not what the
  started code does.

## Follow-ups for the IR

These change the IR files that PR #84 added and belong to the IR owner (#83) or the named leaf;
this contract does not edit them.

- Return structured diagnostics (all errors, with kind and path) from
  `PipelineConfig::validate`, replacing the single `ir_invalid` wrapper.
- Move `needs_forward_in_sequential_stage` into `validate`, so every consumer of
  the IR rejects it.
- Turn `when.event`, `when.status` and `cache.policy` into enums.
- Decide whether a definition with no triggers is valid ("manual only").
- Add an optional-job marker (for example `required: false`) for #103.
- Add a side-effect marker on jobs (for example `side_effects: deploy | publish
  | notify`) for #101/#94.
- Add a `shell` field when a second shell or Windows is supported.
- Provide a host-runnable example; `examples/pipeline.yaml` sets `image` on
  every job and is therefore rejected without `--ignore-image`.

## Version Information

- **Document Version**: 1.0.0
- **Last Updated**: 2026-12-15 (#102: the CLI surface, default definition
  lookup, inspect documents, `state_io` for an unreadable workspace,
  `pipeline validate` exit 3; #100: run state clarifications — `running`
  starts at `run.started`, event types per job and step, the final-write
  failure outcome, file layout and durability, log segments, `first_line`)
- **Target System Version**: 0.1.0
- **Plan semantics**: 1
