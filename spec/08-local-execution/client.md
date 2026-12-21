# Local Execution Contract: Client Contract, Reruns and Commit Readiness

> Part of the [Local Execution Contract](../08-local-execution.md). Client contract, CLI exit codes, reruns and reuse, commit readiness.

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
optional-job marker yet; see [Follow-ups](./decisions.md#follow-ups-for-the-ir). (#103 owns
the implementation.)

