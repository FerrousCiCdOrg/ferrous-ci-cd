# Architecture map: the source tree as it is

> **As of 2026-12-16, `origin/main` at `0062ddb`** (merge of PR [#134], the local
> run CLI of [#102]). This is a snapshot of the code, not a design. The design is
> in [`spec/01-architecture.md`](../spec/01-architecture.md) and
> [`spec/08-local-execution.md`](../spec/08-local-execution.md). When the code
> moves on, re-check the claims below with the commands in
> [How to re-check this map](#how-to-re-check-this-map) and update the date and
> SHA.

The short version:

- Two products live in one crate. The **local run engine** (`ferrous-ci-cd run`,
  `runs ...`, `pipeline validate|emit`) works from the CLI down to the host
  processes and the file-backed state. The **server** (REST API, agents,
  projects, builds, Postgres) has a finished domain model, but the layers
  above it are mostly stubs: the API serves only `/health`, and the
  `agent` / `project` / `build` subcommands only log a line.
- The domain layer has two halves: the original server model
  (`entities`, `value_objects`, `services`, `repositories`, `events`) and the
  local execution model (`execution`, `pipeline_dsl`).
- The dependency rules mostly hold. The exceptions are listed in
  [Dependency-direction check](#3-dependency-direction-check).
- New here? Use the "Read this to learn" column of
  [section 1](#1-source-tree-map) to pick a file, and
  [section 2](#2-implementation-status) to see what works and which Issue
  owns what is missing.

For which process runs where, see the [runtime model](runtime-model.md).

Contents:

1. [Source tree map](#1-source-tree-map)
2. [Implementation status](#2-implementation-status)
3. [Dependency-direction check](#3-dependency-direction-check)
4. [One request through the layers](#4-one-request-through-the-layers)
5. [Domain events](#5-domain-events)
6. [Diagram](#6-diagram)

## 1. Source tree map

Line counts include unit tests. "Read this to learn" names the file to open
first.

### Top-level files

| Path | Holds | Read this to learn |
|---|---|---|
| `src/main.rs` (432 lines) | The `ferrous-ci-cd` binary: the clap command tree, dispatch of local commands before the config is loaded, `run_server`, `run_migrations`, and the TODO handlers of `agent` / `project` / `build` | Which subcommands exist and where each one goes |
| `src/lib.rs` | Crate root: the six modules, the crate-wide lint policy, `init()` (tracing to stderr), `VERSION` | Lint policy ([#118]) and module list |
| `src/config.rs` (689 lines) | `Config` and its sections (`ServerConfig`, `DatabaseConfig`, `StorageConfig`, `SecurityConfig`, `GitConfig`, `AgentConfig`, notification and monitoring), loading from file and environment, `validate()` | Server configuration; see [`spec/04-configuration.md`](../spec/04-configuration.md). Local commands never read it |
| `src/error.rs` (424 lines) | The crate-wide `Error` enum, `Result`, `ErrorResponse` (HTTP status mapping), `From` conversions for `anyhow`, `git2`, `serde_json`, `serde_yaml` | Error kinds shared by every layer |

### `src/domain/` — business rules (no I/O)

| Path | Holds | Read this to learn |
|---|---|---|
| `domain/mod.rs` | Re-exports of the main server types | What the domain exposes by short path |
| `domain/entities/` | Server aggregates and entities: `pipeline.rs` (aggregate root), `build.rs`, `project.rs`, `agent.rs`, `user.rs`, `job.rs`, `stage.rs`, `artifact.rs`, `workspace.rs` | State machines of builds, jobs, stages, agents; which entity records which `DomainEvent` |
| `domain/value_objects/` | Typed IDs (`*_id.rs`), `build_status.rs`, and `pipeline_config.rs` — the pipeline **IR** (`PipelineConfig`) with its validation (job graph, cycles) | The pipeline intermediate representation: `pipeline_config.rs` |
| `domain/pipeline_dsl/` | The typed Rust front-end (builder) that lowers to `PipelineConfig` | How to write a pipeline in Rust; see [`spec/07-pipeline-definition.md`](../spec/07-pipeline-definition.md) |
| `domain/repositories/` | Repository traits: `PipelineRepository`, `BuildRepository` (+ `BuildQueryOptions`), `ProjectRepository`, `AgentRepository`, `UserRepository` | The persistence contract of the server model |
| `domain/services/` | `PipelineService`, `BuildService`, `AgentService`: load through a repository, call the entity, save, publish the entity's events | The server-side domain operations |
| `domain/events.rs` | `DomainEvent` (14 variants), `EventPublisher` and `EventHandler` traits, `InMemoryEventPublisher` | Server domain events; see [section 5](#5-domain-events) |
| `domain/execution/` | The local execution model of spec 08 | Start with `execution/mod.rs`; it maps each file to its Issue |
| `execution/plan.rs` | `ExecutionPlan::build` (validated DAG, stage barriers, `needs`, topological order), `PlanOptions` | How a definition becomes a runnable plan ([#99]) |
| `execution/scheduling.rs` | Condition, skip, retry, run-status and required-jobs verdict rules | Why a job ran, was skipped or blocked ([#99]) |
| `execution/attempt.rs`, `preflight.rs`, `step.rs`, `output.rs`, `cancel.rs` | `run_attempt` (steps of one attempt, stop at the first failure), pre-spawn checks, step types, bounded output, cancellation token | How one job attempt runs ([#98]) |
| `execution/run.rs` | The `Run` aggregate (Run > Job > Attempt > Step), its `RunEventType` events, `RunId`, owner record | Run state and the `ferrous.run-result/v1` document ([#100]) |
| `execution/store.rs`, `identity.rs`, `redaction.rs`, `diagnostic.rs`, `observer.rs` | Store value types (event pages, log slices, errors), source/definition/engine identity, secret redaction, plan diagnostics, observer events | Run storage contract, identity and redaction ([#100]) |
| `execution/ports.rs` | Port traits: `CommandRunner`, `ExecutionObserver`, `RunRepository`, `RunWriter`, `WorkspaceInspector` | What infrastructure must implement for local runs |

### `src/application/` — use cases and composition roots

| Path | Holds | Read this to learn |
|---|---|---|
| `application/mod.rs` | `Application` — the server composition root: builds the three domain services over **in-memory** repositories and an `InMemoryEventPublisher` | How the server is wired today (placeholder, [#49]) |
| `application/local.rs` (502 lines) | `LocalApplication` — the local composition root: `open`, `load_definition`, `read_definition`, `prepare`, `begin`, `queries`; re-exports the domain execution types clients render | The entry point every local client calls |
| `use_cases/local_run.rs` (1014 lines) | `LocalRunCoordinator`: runs a plan under a concurrency cap, retries, skips, reports to an observer | The scheduler loop ([#99]) |
| `use_cases/run_state.rs` (963 lines) | `RunStateService::begin`, `ActiveRun::execute`, `RunQueries` (get, list, events, log, cancel), recovery of interrupted runs, `LocalRunError` | Starting, recording and inspecting a run ([#100]) |
| `use_cases/run_recorder.rs` (546 lines) | `RunRecorder` (observer and output sink that writes to a `RunWriter`), `RedactingWriter`, `RedactingSink` | Where events and logs are persisted and redacted ([#100]) |
| `use_cases/migration.rs` | Schema migration use case over `infrastructure::database` | `migrate` and the auto-migrate step ([#47]) |
| `use_cases/build.rs`, `pipeline.rs`, `project.rs`, `agent.rs` | One `// TODO` line each | Nothing yet ([#51], [#50], [#52], [#53]) |
| `dto/run.rs` (434 lines) | Versioned local documents (`ferrous.error/v1`, `ferrous.validation/v1`, run list, event page, log slice, cancel) and `ErrorCode` / `LocalError` | The JSON the CLI prints |
| `dto/build.rs`, `pipeline.rs`, `project.rs`, `agent.rs`, `user.rs` | Plain serde structs (`BuildDto`, ...) | Defined but not used anywhere yet |

### `src/infrastructure/` — adapters

| Path | Holds | Read this to learn |
|---|---|---|
| `infrastructure/database/` | `pool.rs` (`connect`, `DatabasePool` for Postgres or SQLite, `redact_url`), `migrations.rs` (embedded migrators, `run_migrations`) | Database connection and schema ([#47]) |
| `infrastructure/repositories/in_memory.rs` | `InMemoryPipelineRepository`, `InMemoryBuildRepository`, `InMemoryAgentRepository` | The only repository implementations (no project or user one) |
| `infrastructure/repositories/postgres.rs` | One `// TODO` line | Nothing yet ([#48]) |
| `infrastructure/storage/run_store.rs`, `run_logs.rs` | `FileRunStore` / `FileRunWriter` under `<workspace>/.ferrous/state/` (implements `RunRepository`, `RunWriter`), bounded log files | Local run persistence ([#100]) |
| `infrastructure/process/host_runner.rs` | `HostProcessRunner` (implements `CommandRunner`): `/bin/sh -c`, process groups, timeout, cancellation | How a step is spawned ([#98]) |
| `infrastructure/git/workspace.rs` | `FsWorkspaceInspector` (implements `WorkspaceInspector`): workspace root, branch, source identity and digest | Source identity of a local run ([#100]) |
| `infrastructure/git/mod.rs` | The module plus a `// TODO: Implement Git operations using git2` | Clone/fetch is not there ([#57]) |
| `infrastructure/pipeline_source/mod.rs` | YAML / TOML / JSON text to `PipelineConfig` and back (`from_str`, `from_path`, `to_string`) | Text front-ends of the IR ([#83]) |

### `src/presentation/` — entry points

| Path | Holds | Read this to learn |
|---|---|---|
| `presentation/cli/local.rs` (1094 lines) | `run`, `runs list`, `show`, `events`, `logs`, `cancel`, `pipeline validate --format json`; output formats, exit codes, interrupt handling | The local CLI ([#102]); exit codes of spec 08 |
| `presentation/cli/mod.rs` | `migrate` and `auto_migrate` handlers | The database subcommand |
| `presentation/api/mod.rs` | `create_server`: an axum router with only `GET /health`; the `Application` argument is unused | The REST API ([#54]) |

### Tests

Integration tests sit in `tests/` (see [`tests/README.md`](../tests/README.md)).
For the local engine: `host_runner_tests.rs`, `scheduler_tests.rs`,
`run_state_tests.rs`, `run_cli_tests.rs`, `pipeline_cli_tests.rs`. For the
pipeline IR and its text front-ends: `pipeline_frontend_tests.rs`. For the server
domain model: `build_tests.rs`, `agent_tests.rs`, `pipeline_tests.rs`,
`event_tests.rs`, `integration_test.rs`, and `tests/common` / `tests/e2e`, which
build the domain services over the in-memory repositories directly.

## 2. Implementation status

**Implemented** = behaviour exists and is reachable or tested. **Partial** =
some of the module works, the rest is missing. **Stub** = only a `// TODO`, or
code that does nothing. **Not started** = no file yet.

| Area | Status | Notes | Owning Issue(s) |
|---|---|---|---|
| Domain: entities, value objects, services, repository traits, events | Implemented | Tested through `tests/` with in-memory repositories; not reachable from any entry point yet | — |
| Domain: pipeline IR, Rust DSL | Implemented | | [#83] (closed) |
| Domain: execution (plan, scheduling, attempt, run aggregate, ports, redaction) | Implemented | Policy types are not there | [#97]–[#100] (closed); policy [#101] |
| Application: local run (`local.rs`, `local_run.rs`, `run_state.rs`, `run_recorder.rs`, `dto/run.rs`) | Implemented | Rerun and the commit-readiness verdict are not there | [#99], [#100], [#102] (closed); [#103], [#104]; follow-ups [#135] |
| Application: migration use case | Implemented | | [#47] (closed) |
| Application: `Application` (server wiring) | Partial | Always uses in-memory repositories; no database pool; nothing calls its services | [#49] |
| Application: build / pipeline / project / agent use cases | Stub | One `// TODO` line each | [#51], [#50], [#52], [#53] |
| Application: server DTOs (`dto/build.rs` etc.) | Partial | Structs defined, never used | [#50]–[#53] |
| Infrastructure: database pool and migrations | Implemented | | [#47] (closed); follow-ups [#121] |
| Infrastructure: in-memory repositories | Partial | Pipeline, build and agent only; none for `ProjectRepository` or `UserRepository` | — (no Issue found) |
| Infrastructure: Postgres repositories | Stub | `postgres.rs` is one `// TODO` | [#48]; e2e on Postgres [#62] |
| Infrastructure: host runner, file run store, workspace inspector | Implemented | Unix only (Windows deferred) | [#98], [#100] (closed) |
| Infrastructure: Git clone/fetch/checkout | Stub | `git/mod.rs` TODO; only the local inspector exists | [#57] |
| Infrastructure: artifact storage | Not started | `storage/` holds only the run store | [#58] |
| Infrastructure: pipeline text front-ends | Implemented | | [#83] (closed) |
| Presentation: local CLI (`run`, `runs ...`, `pipeline validate`, `pipeline emit`) | Implemented | `emit` is handled in `main.rs`, not in `presentation/` | [#102] (closed); follow-ups [#135] |
| Presentation: `migrate` subcommand | Implemented | `presentation/cli/mod.rs::migrate`, `--target` supported; [#56] is still open | [#56] |
| Presentation: `server` / REST API | Stub | Only `GET /health`; `create_server` ignores the `Application` | [#54] |
| Presentation: `agent`, `project`, `build` subcommands | Stub | `main.rs:374-432` only log a line (9 TODOs) | [#55] |
| Presentation: TUI | Not started | | [#59] (prototype), [#106] |
| Presentation: stdio MCP server | Not started | | [#105] |
| Execution policy / trust, local CD | Not started | | [#101], [#94], [#107] |
| Crate documentation (`#![allow(missing_docs)]` in `lib.rs`) | Partial | | [#61] |

## 3. Dependency-direction check

Rules from `spec/01-architecture.md`: the domain depends on no other layer; the
application depends only on the domain (except the documented composition roots);
infrastructure implements domain interfaces; presentation depends only on the
application. The spec's "Composition Root Exception" allows infrastructure
imports in `Application::new` (`src/application/mod.rs`), in the migration use
case (`src/application/use_cases/migration.rs`) and in `LocalApplication`
(`src/application/local.rs`).

Checked with `grep -rn 'crate::' src` (and `ferrous_ci_cd::` in `src/main.rs`).

### Allowed by the composition-root exception

| Location | Import |
|---|---|
| `src/application/mod.rs:86`, `:91`, `:96` | `infrastructure::repositories::in_memory::*` (placeholder wiring, [#49]) |
| `src/application/use_cases/migration.rs:17`, `:89` | `infrastructure::database` |
| `src/application/local.rs:26-29` | `infrastructure::{git, pipeline_source, process, storage}` |

### Violations and open points

| # | Location | What | Covered by |
|---|---|---|---|
| V1 | `src/main.rs:7`, `src/main.rs:8`, used at `src/main.rs:296-308` | The binary's CLI code imports `domain::PipelineConfig` and `infrastructure::pipeline_source` directly for `pipeline emit`, skipping the application layer (`pipeline validate` already goes through `LocalApplication`) | [#136] ([#55] covers only the `agent`/`project`/`build` handlers) |
| V2 | `src/application/use_cases/run_state.rs:621`, `:622` | The unit tests of a use case (`#[cfg(all(test, unix))]`) import `infrastructure::git::FsWorkspaceInspector` and `infrastructure::storage::FileRunStore`. Test-only; the shipped code is clean | [#137] |
| V3 | `src/application/local.rs:37-41`, used by `src/presentation/cli/local.rs:16-19` | Presentation reaches domain types (`Run`, `RunEventRecord`, `CancellationToken`, ...) through `pub use` re-exports. The import path follows the rule, but the CLI renders the domain `Run` as the `ferrous.run-result/v1` document | Partly: [#135], item "The domain `Run` doubles as the `ferrous.run-result/v1` document" |
| V4 | `src/presentation/cli/mod.rs:15`, `:74`; `src/application/mod.rs:7`; `src/application/use_cases/migration.rs:15`, `:87`; `src/infrastructure/database/pool.rs:10`; `src/main.rs:10` (`Config`) | `crate::config` is a top-level module that spec 01 does not place in any layer; presentation, application and infrastructure all import it | [#138] (spec gap, not a code defect) |

Notes that are not violations:

- The domain imports `crate::Error` / `crate::Result` (`src/error.rs`) everywhere,
  as spec 01 ("Domain Layer: Uses `Result<T, Error>`") intends. `error.rs` itself
  has `From` conversions for `git2` and `serde_yaml` (`src/error.rs:305`, `:319`),
  so the domain compiles against those types through the shared error.
- `src/domain/pipeline_dsl/mod.rs:18` and `:59` mention
  `crate::infrastructure::pipeline_source` in rustdoc links only.
- `src/domain/execution/cancel.rs:4` uses `tokio::sync::watch` and
  `src/domain/events.rs` uses `tokio::sync::Mutex` in `InMemoryEventPublisher`.
  These are sync primitives, not I/O; spec 08 forbids Tokio *process* types in
  the domain, and none are used.
- Infrastructure imports only `domain`, `error` and `config`. No module imports
  `presentation` except `src/main.rs`.
- [#97] (closed) required "no domain-to-infrastructure imports"; that holds.

## 4. One request through the layers

### Run a pipeline locally (implemented)

`ferrous-ci-cd run` in a workspace:

| Step | Layer | Code |
|---|---|---|
| 1. Parse and dispatch before any config is read | binary | `src/main.rs:253` (`Commands::Run` → `local::run`) |
| 2. CLI adapter | presentation | `src/presentation/cli/local.rs:482` `run`, `:490` `execute_run` |
| 3. Open the workspace | application | `src/application/local.rs:175` `LocalApplication::open` (root from `FsWorkspaceInspector::resolve_root`) |
| 4. Load the definition | application → infrastructure | `local.rs:211` `load_definition` → `:121` `read_definition` → `src/infrastructure/pipeline_source/mod.rs:108` `from_str` → `PipelineConfig::validate` (`src/domain/value_objects/pipeline_config.rs:244`) |
| 5. Build the plan | application → domain | `local.rs:302` `prepare` → `src/domain/execution/plan.rs:253` `ExecutionPlan::build` |
| 6. Allocate and persist the run (queued) | application → domain → port → infrastructure | `local.rs:342` `begin` → `src/application/use_cases/run_state.rs:164` `RunStateService::begin` → `WorkspaceInspector::identity` (`src/domain/execution/ports.rs:248`, impl `src/infrastructure/git/workspace.rs:73`) → `Run::queue` (`src/domain/execution/run.rs:612`) → `RunRepository::create` (`ports.rs:96`, impl `src/infrastructure/storage/run_store.rs:617`) |
| 7. Execute | application | `run_state.rs:295` `ActiveRun::execute` → `src/application/use_cases/local_run.rs:188` `LocalRunCoordinator::execute` |
| 8. Run each job attempt | domain service → port → infrastructure | `local_run.rs:552` → `src/domain/execution/attempt.rs:64` `run_attempt` → `CommandRunner::run_step` (`ports.rs:50`, impl `src/infrastructure/process/host_runner.rs:131`) |
| 9. Record transitions and output | application → port → infrastructure | `src/application/use_cases/run_recorder.rs:469` (`ExecutionObserver for RunRecorder`), `:503` (`OutputSink`) → `RunWriter::append_events` / `save` / `write_log` (`ports.rs:195`, `:205`, `:213`, impl `run_store.rs:855` `FileRunWriter`) |
| 10. Follow and print | presentation → application | `cli/local.rs:553` `follow_run` → `RunQueries::events` (`run_state.rs:552`) → `RunRepository::read_events` |

### Trigger a server build (not wired)

`ferrous-ci-cd build trigger --project p --branch b` and the API:

| Step | Layer | Code | State |
|---|---|---|---|
| CLI | binary | `src/main.rs:284` → `handle_build_command` (`:410`) | Logs a line; `// TODO` at `:417` ([#55]) |
| API | presentation | `src/presentation/api/mod.rs:10` `create_server` | Only `/health`; no build route ([#54]) |
| Use case | application | `src/application/use_cases/build.rs` | `// TODO` ([#51]) |
| Domain service | domain | `src/domain/services/build.rs:30` `BuildService::create_build`, reachable as `Application::build_service()` (`src/application/mod.rs:74`) | Implemented; no caller in `src/` |
| Repository trait | domain | `src/domain/repositories/build.rs:39` `BuildRepository` (`save` at `:41`) | Implemented |
| Repository impl | infrastructure | `src/infrastructure/repositories/in_memory.rs:116` `InMemoryBuildRepository`; `postgres.rs` | In-memory only; Postgres is a stub ([#48]) |

## 5. Domain events

### Server `DomainEvent`s (`src/domain/events.rs`)

Every variant is recorded by an entity method and returned by the entity's
`take_events()`. A domain service publishes them through `EventPublisher::publish_batch`
(the line numbers in the "Published by" column point at that call).
The only publisher implementation is `InMemoryEventPublisher`, created in
`Application::new` (`src/application/mod.rs:37`) and stored in a field marked
`#[allow(dead_code)]`. **No `EventHandler` is implemented anywhere**, so nothing
consumes these events today except the tests (`tests/event_tests.rs`,
`tests/common`).

| Event | Recorded by | Published by | Consumed by |
|---|---|---|---|
| `BuildCreated` | `Build::new` (`entities/build.rs:134`) | `BuildService::create_build` (`services/build.rs:49`) | none |
| `BuildStarted` | `Build::start` (`build.rs:190`) | `BuildService::start_build` (`:67`) | none |
| `BuildCompleted` | `Build::succeed` (`build.rs:210`), `Build::fail` (`build.rs:231`, status `Failed`) | `complete_build` (`:85`), `fail_build` (`:103`) | none |
| `BuildCancelled` | `Build::cancel` (`build.rs:251`) | `cancel_build` (`:121`) | none |
| `PipelineCreated` | `Pipeline::new` (`entities/pipeline.rs:72`) | `PipelineService::create_pipeline` (`services/pipeline.rs:50`) | none |
| `PipelineConfigUpdated` | `Pipeline::update_config` (`pipeline.rs:116`) | `update_config` (`:79`) | none |
| `PipelineEnabled` / `PipelineDisabled` | `pipeline.rs:132` / `:145` | `enable_pipeline` (`:97`) / `disable_pipeline` (`:115`) | none |
| `ProjectCreated` | `Project::new` (`entities/project.rs:108`) | **nobody** (no project service or use case) | none |
| `AgentRegistered` | `entities/agent.rs:120` | `AgentService::register_agent` (`services/agent.rs:50`) | none |
| `AgentDisconnected` | `agent.rs:172` | `disconnect_agent` (`:83`), `cleanup_dead_agents` (`:134`) | none |
| `UserCreated`, `UserPasswordChanged`, `UserDeactivated` | `entities/user.rs:96`, `:147`, `:182` | **nobody** (no user service or use case) | none |

Compared with [`spec/05-events.md`](../spec/05-events.md):

- The 14 variants and their fields match the spec.
- The spec says entities' events are "persisted via the repository's `save()`".
  The code publishes them from the domain services instead; no repository
  stores events.
- The spec lists subscribers (notifications, metrics, webhooks, deployment
  triggers) and a `DatabaseEventPublisher`. None exist; `EventHandler` and
  `interested_in()` are defined with no implementation.
- `ProjectCreated` and the three user events are recorded but never published.

### Local run events (`RunEventType`, `src/domain/execution/run.rs:452`)

These are separate from `DomainEvent`, as spec 05 ("Event Ordering") and spec 08
("Event stream") say: `run.queued`, `run.started`, `run.cancel_requested`,
`run.finished`, `run.interrupted`, `job.started`, `job.finished`,
`job.skipped`, `job.blocked`, `attempt.started`, `step.started`,
`step.finished`, `diagnostic`.

- **Produced by** the `Run` aggregate's transition methods as `PendingEvent`s.
- **Numbered and written by** `RunStateService::begin` and `recover`
  (`run_state.rs`) and `RunRecorder` (`run_recorder.rs`), through
  `RunWriter::append_events` into `FileRunStore`.
- **Consumed by** `RunQueries::events` (`run_state.rs:552`), which the CLI uses
  in `runs events` (`cli/local.rs:791`) and to follow a run (`cli/local.rs:553`).
  The TUI ([#106]) and MCP ([#105]) are the planned next consumers.

## 6. Diagram

Arrows are real `use` dependencies in `src/`. Dashed arrows are allowed by the
composition-root exception. Arrows labelled `V1` to `V4` are the open points in
[section 3](#3-dependency-direction-check). Crate-wide `error` imports are left
out.

```mermaid
flowchart TB
  subgraph BIN["binary"]
    main["main.rs"]
  end
  subgraph PRES["presentation"]
    cli_local["cli/local.rs"]
    cli_mod["cli/mod.rs migrate"]
    api["api/mod.rs health only"]
  end
  subgraph APP["application"]
    app_root["mod.rs Application"]
    app_local["local.rs LocalApplication"]
    uc_run["use_cases run_state, local_run, run_recorder"]
    uc_mig["use_cases/migration.rs"]
    uc_stub["use_cases build, pipeline, project, agent STUB"]
    dto["dto"]
  end
  subgraph DOM["domain"]
    exec["execution and ports"]
    model["entities, value_objects, pipeline_dsl"]
    svc["services"]
    repo["repositories traits"]
    events["events.rs"]
  end
  subgraph INFRA["infrastructure"]
    inmem["repositories/in_memory.rs"]
    pg["repositories/postgres.rs STUB"]
    db["database"]
    store["storage run_store"]
    proc["process host_runner"]
    git["git workspace"]
    src_fe["pipeline_source"]
  end
  config["config.rs"]

  main --> cli_local
  main --> cli_mod
  main --> api
  main --> app_root
  main -- "V1" --> model
  main -- "V1" --> src_fe
  cli_local --> app_local
  cli_local --> uc_run
  cli_local --> dto
  cli_mod --> uc_mig
  api --> app_root
  app_local --> uc_run
  app_local -- "V3 re-export" --> exec
  app_local -.-> src_fe
  app_local -.-> store
  app_local -.-> proc
  app_local -.-> git
  app_root --> svc
  app_root --> events
  app_root -.-> inmem
  uc_mig -.-> db
  uc_run --> exec
  uc_run -- "V2 tests only" --> store
  uc_run -- "V2 tests only" --> git
  dto --> exec
  svc --> repo
  svc --> events
  svc --> model
  exec --> model
  inmem --> repo
  store --> exec
  proc --> exec
  git --> exec
  src_fe --> model
  cli_mod -- "V4" --> config
  app_root -- "V4" --> config
  uc_mig -- "V4" --> config
  db -- "V4" --> config
```

## How to re-check this map

```bash
git fetch origin && git log -1 --format='%h %cd' --date=short origin/main
# Imports that cross layers
grep -rn 'crate::\(application\|infrastructure\|presentation\)' src/domain
grep -rn 'crate::\(infrastructure\|presentation\)' src/application
grep -rn 'crate::\(domain\|infrastructure\)' src/presentation
grep -n 'ferrous_ci_cd::' src/main.rs
# Stubs
grep -rn 'TODO' src
# Event producers and publishers
grep -rn 'DomainEvent::[A-Z][A-Za-z]* *{' src/domain/entities
grep -rn 'publish_batch\|impl EventHandler' src
```

<!-- Issue and PR links -->
[#47]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/47
[#48]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/48
[#49]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/49
[#50]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/50
[#51]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/51
[#52]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/52
[#53]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/53
[#54]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/54
[#55]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/55
[#56]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/56
[#57]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/57
[#58]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/58
[#59]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/59
[#61]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/61
[#62]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/62
[#83]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/83
[#94]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/94
[#97]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/97
[#98]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/98
[#99]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/99
[#100]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/100
[#101]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/101
[#102]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/102
[#103]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/103
[#104]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/104
[#105]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/105
[#106]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/106
[#107]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/107
[#118]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/118
[#121]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/121
[#134]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/pull/134
[#135]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/135
[#136]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/136
[#137]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/137
[#138]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/138
