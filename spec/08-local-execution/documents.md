# Local Execution Contract: Result, Events, Logs and Errors

> Part of the [Local Execution Contract](../08-local-execution.md). The result, event stream, log and error documents.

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
- `verdict` follows [Commit readiness](./client.md#commit-readiness).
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
  server domain events in [Events](../05-events.md).
- First-release types: `run.queued`, `run.started`, `run.cancel_requested`
  (at most once per run; repeated cancel requests append nothing),
  `run.finished` (carries the terminal status and verdict), `run.interrupted`,
  `job.started`, `job.finished` (status, `skip_reason`/`block_reason`, flaky),
  `job.skipped`, `job.blocked`, `attempt.started`, `step.started`,
  `step.finished`, `diagnostic` (warnings attached to the run). Recovery
  ([Interruption](./identity-lifecycle.md#interruption-and-recovery)) appends `step.finished` and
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
  ([Persistence](./parity-persistence.md#persistence)); if the failed write was the snapshot after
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
  ([Secrets](./environment-policy.md#secrets-and-redaction)) before it is written anywhere.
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

