# Local Execution Contract: Plan and Scope

> Part of the [Local Execution Contract](../08-local-execution.md). Layer mapping, the execution plan, the supported IR subset and diagnostics.

## Layer mapping

The contract follows [Architecture](../01-architecture.md): the domain owns the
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
([Domain Model](../02-domain-model.md)). A `Build` carries project, agent and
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
([Reruns](./client.md#reruns-and-reuse)); every other job is reported as `skipped` with
reason `not_selected`. A run with any `not_selected` job is **partial** and can
never be commit-ready.

## Supported IR subset

The plan builder decides, field by field, what the first release executes. A
field is either supported, rejected before anything is spawned, or accepted
with a warning because ignoring it cannot change an outcome.

| IR field | First release | Diagnostic |
|---|---|---|
| `version` | Supported (`"1.0"`) | other value: `unsupported_version` error |
| `triggers` | Not used locally; see [Decision D3](./decisions.md#decisions) | none |
| `environment` (pipeline, job) | Supported, see [Environment](./environment-policy.md#environment) | `FERROUS_*` key: `reserved_env` error; empty key, or a key or value containing `=` (key only) or NUL: `invalid_value` error |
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
with code 3 ([Exit codes](./client.md#cli-exit-codes)).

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
IR (see [Follow-ups](./decisions.md#follow-ups-for-the-ir)).

