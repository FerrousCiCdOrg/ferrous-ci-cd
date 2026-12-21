# Local Execution Contract: Environment, Shells and Execution Policy

> Part of the [Local Execution Contract](../08-local-execution.md). Environment precedence, shells and platforms, execution policy, secrets and redaction.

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
  (see [D13](./decisions.md#decisions)); it is not a sandbox either.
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

