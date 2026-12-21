# Local Execution Contract: Parity and Persistence

> Part of the [Local Execution Contract](../08-local-execution.md). The parity contract, persistence, file layout and durability.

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
precedence levels 1–4 ([Environment](./environment-policy.md#environment)) as a whole. It never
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
- Redaction ([Secrets](./environment-policy.md#secrets-and-redaction)) is applied by the application
  before anything reaches the store: output by a streaming redactor per
  stream, documents and events on their free-text fields only (`command`,
  `commands`, `error`, `output_error`, `message`, excerpt `lines`), so a secret
  that happens to equal a status name cannot corrupt a document. Documents
  returned to the starting client are redacted the same way.

