# Local Execution Contract: Decisions and Follow-ups

> Part of the [Local Execution Contract](../08-local-execution.md). Design decisions and follow-ups for the IR.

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

