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
  are rejected (see [Supported subset](./08-local-execution/plan.md#supported-ir-subset)), never silently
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
| Host execution on Windows | Deferred (see [Decision D11](./08-local-execution/decisions.md#decisions)) |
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
can. Trust decisions ([Execution policy](./08-local-execution/environment-policy.md#execution-policy)) are therefore about
*whether* to run a definition at all, not about limiting it while it runs. No
client, document or output may describe host execution as sandboxed or
isolated.

## Parts

The contract is split by topic. Open only the part you need.

| Part | Contents |
| --- | --- |
| [Plan and Scope](./08-local-execution/plan.md) | Layer mapping, the execution plan, the supported IR subset and diagnostics |
| [Identity and Lifecycle](./08-local-execution/identity-lifecycle.md) | Run, job, step, workspace, source and definition identity; states, retries, cancellation, ownership and recovery |
| [Result, Events, Logs and Errors](./08-local-execution/documents.md) | The result, event stream, log and error documents |
| [Client Contract, Reruns and Commit Readiness](./08-local-execution/client.md) | Client contract, CLI exit codes, reruns and reuse, commit readiness |
| [Environment, Shells and Execution Policy](./08-local-execution/environment-policy.md) | Environment precedence, shells and platforms, execution policy, secrets and redaction |
| [Parity and Persistence](./08-local-execution/parity-persistence.md) | The parity contract, persistence, file layout and durability |
| [Decisions and Follow-ups](./08-local-execution/decisions.md) | Design decisions and follow-ups for the IR |

## Version Information

- **Document Version**: 1.0.0
- **Last Updated**: 2026-12-15 (#102: the CLI surface, default definition
  lookup, inspect documents, `state_io` for an unreadable workspace,
  `pipeline validate` exit 3; #100: run state clarifications — `running`
  starts at `run.started`, event types per job and step, the final-write
  failure outcome, file layout and durability, log segments, `first_line`)
- **Target System Version**: 0.1.0
- **Plan semantics**: 1
