# Runtime model: which process runs where

> **As of 2026-12-24, `origin/main` at `54e1a31`.** "Today" sections describe
> what the code does at that commit. "Target" sections describe what we intend
> to build; nothing in them exists unless it says so. References like
> `src/main.rs:317` point at that commit.

The short version:

- **Local runs need no server.** `ferrous-ci-cd run` is one process on your
  machine. It works today and is the first release
  ([#92](https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/92)).
- **The server mode is optional and mostly unbuilt**
  ([#96](https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/96)). Today
  `server` migrates the database and answers `/health`. No build runs on it, and
  `agent start` only logs a line.
- **Target:** `server` handles the API and hands out builds; `agent` runs them.
  Agents poll the server over HTTP. PostgreSQL is the queue. There is no Redis,
  no RabbitMQ and no leader election.

Contents: [Decisions](#1-decisions) · [Today](#2-today) ·
[Target](#3-target) · [Diagrams](#4-diagrams) ·
[Mismatches](#5-mismatches-between-the-files-and-the-model) ·
[Spec differences](#6-where-the-spec-disagrees)

## 1. Decisions

All of these are targets, except migrations, which already work this way.

| Question | Decision |
|---|---|
| What does `server` do? | API, scheduling and dead-agent cleanup in one process. It never runs build commands |
| Where does `agent start` run? | As its own process, on any machine that can reach the server over HTTP(S) |
| How do they talk? | The agent polls the server's REST API. The server never calls an agent |
| What is handed out? | A whole build. All its jobs run on one agent |
| Who schedules, and what stops double execution? | Any server replica, through one atomic claim in PostgreSQL |
| Where is the workspace? | On the agent's own disk, never shared |
| Where are artifacts? | Uploaded to the server. One replica: a local directory. Several: S3-compatible storage |
| Redis or RabbitMQ? | Neither |
| Who runs migrations? | The server at startup. `migrate` is the manual alternative |

## 2. Today

### Processes

| Command | What it really does | Missing piece |
|---|---|---|
| `run`, `runs ...`, `pipeline ...` | Work without config, server or database (`src/main.rs:242-256`) | — |
| `server` | Validates the config, migrates, then serves HTTP (`src/main.rs:317-356`). The only route is `/health` (`src/presentation/api/mod.rs:12`) | REST API: [#54] |
| `migrate` | Applies pending migrations (`src/main.rs:358-372`) | Listing applied and pending versions: [#56] |
| `agent start`, `list`, `register` | Log one line and exit (`src/main.rs:374-390`) | Use cases: [#53]. CLI handlers: [#55] |
| `project ...`, `build ...` | Log one line and exit (`src/main.rs:392-432`) | CLI handlers: [#55] |

### State and coordination

| Topic | Today | Missing piece |
|---|---|---|
| Server state | In memory, so it is lost on restart and separate in each replica (`src/application/mod.rs:50-60`, `src/application/mod.rs:113-132`) | PostgreSQL repositories: [#48]. Wiring: [#49] |
| Schema | Tables exist for users, projects, pipelines, agents, builds, stages, jobs and artifacts (`migrations/postgres/20261116000001_initial_schema.sql`). No code reads or writes them | [#48] |
| Scheduling | None. Nothing in `src/` moves a pending build to an agent | [#153] |
| Double execution | Not prevented. `BuildService` loads, changes and saves without a lock (`src/domain/services/build.rs:170-183`). It is harmless only because nothing runs builds | [#153] |
| Heartbeat | `heartbeat` and `cleanup_dead_agents` exist (`src/domain/services/agent.rs:56`, `src/domain/services/agent.rs:124`), but only tests use them | [#53], [#153] |
| Source checkout | None on the server side (`src/infrastructure/git/mod.rs:6`) | [#57] |
| Artifacts | An entity and a table, but no storage | [#58] |
| Build logs | A read port with no implementation (`src/domain/build_logs.rs:1-4`) | [#153] |
| Redis, RabbitMQ | Listed in `Cargo.toml:58-59`. No code in `src/` uses them | [#129] |

## 3. Target

### Local execution: no server at all

`ferrous-ci-cd run` starts the pipeline's commands as child processes and keeps
its state in `<workspace>/.ferrous/state/`. There is no daemon, database, agent
or container. The contract is
[`spec/08-local-execution.md`](../spec/08-local-execution.md). Nothing below
applies to it, and it must never come to depend on anything below.

The two modes share the execution engine: an agent should run a claimed build
through the same planner and host runner ([#156]). Two limits then carry over. Commands
run as ordinary processes of the agent's user, **not in a sandbox**, and
container `image` execution is deferred.

### Process layout

`server` is one process that serves the API, answers build claims and
periodically cleans up after dead agents. `agent` is a separate process, even on
a single machine.

- **Why:** build commands are arbitrary code. The server holds the database URL
  and the JWT secret, so builds must not run beside them. One layout also means
  one code path to test.
- **Rejected:** an agent embedded in the server, because it exposes those
  secrets and adds a second path. A separate scheduler process, because a claim
  is a single query and does not justify another deployment.

### Agent and server communication

The agent opens every connection, using the server's REST API:

1. **Register**, and receive an agent identity.
2. **Send heartbeats** every `agents.heartbeat_interval` (30 s by default). The
   reply says whether to cancel a build.
3. **Claim** a build when it has free capacity. The reply contains the build and
   its pipeline definition.
4. **Report** job states, log chunks and artifacts, then the final result.

- **Why:** outbound HTTP works through NAT and firewalls. It reuses the existing
  web stack, and the heartbeat and timeout settings already exist
  (`src/config.rs:223-229`). A few seconds of polling delay is fine for CI.
- **Rejected:** gRPC, which adds a second protocol, port and toolchain for no
  need we have today. A message queue, which adds a broker to operate and gives
  every agent broker credentials. Both can be reconsidered if polling becomes a
  measured problem.

An agent needs only the server URL, its token and Git credentials. It must not
need the database URL or JWT secret, although today every `agent` command loads
the full server config (`src/main.rs:268`). These endpoints and the token are
not specified yet: [#152].

### Scheduling and double execution

Agents pull work, so no component has to pick an agent. The replica that
receives a claim runs one transaction:

```sql
-- Sketch, not existing code. The same transaction first locks the agent's row
-- and checks that the agent is alive and has free capacity.
UPDATE builds SET status = 'running', agent_id = $1, started_at = now()
WHERE id = (
    SELECT id FROM builds WHERE status = 'pending'
    ORDER BY created_at
    LIMIT 1 FOR UPDATE SKIP LOCKED
)
RETURNING *;
```

Two replicas can run this at the same moment and never get the same build. The
number of replicas therefore does not matter.

The claim alone does not cover crashes, lost connections or stale writes. These
rules do:

| Situation | Rule |
|---|---|
| Agent silent for longer than `agents.agent_timeout` (120 s by default) | Any replica marks its running builds as failed ("agent lost"). They are **not** requeued. The update is conditional, so several replicas may do it safely |
| Agent cannot reach the server | It stops its builds before `agent_timeout` expires |
| Agent process restarts before `agent_timeout` | When it registers again, the server marks the builds it still held as failed. Otherwise its new heartbeats would keep them running forever |
| Claim succeeds, but the reply is lost | The agent repeats the claim with the same request ID and gets the same build back |
| Late report for a build that is finished, or that belongs to another agent | The server rejects it |
| Any other change to a build | The update must check the current status in the database. Today's load, change and save could write an old `pending` back over a claim, and the build would run twice |

All timeouts use the database clock, so clock differences between replicas do not
matter. The agent counts from the moment it sent its last acknowledged heartbeat,
and leaves enough time to stop its commands. An agent that is killed or suspended
cannot stop them, so commands may outlive a failed build. The server still never
starts that build again.

Failing a lost build instead of requeuing it is deliberate. Its commands may
already have deployed something. It also matches the domain model, where a
running build can only finish (`src/domain/value_objects/build_status.rs:36-42`).
A user can trigger a new build.

- **Why a whole build:** the domain already starts a *build* on *one* agent
  (`src/domain/entities/build.rs:300`). A workspace belongs to one build and is
  local to its agent (`spec/02-domain-model.md:531`). The local engine also runs
  a whole plan, so jobs need no file transfer between machines. "Distributed"
  therefore means many builds across many agents.
- **The cost:** one large build cannot spread over several agents.
- **Rejected:** claiming single jobs, which needs a server-side job graph and
  workspace transfer. Leader election, which adds a failure mode that a row lock
  avoids. A separate queue, which can disagree with the database about a build's
  state.

SQLite has no `SKIP LOCKED`. It stays limited to one server process, for
development.

### Workspaces, artifacts and logs

| Data | Location | Shared? |
|---|---|---|
| Workspace, checkout and cache | The agent's local disk. The workspace is removed after the build | No |
| Artifacts, one server | A directory on the server's volume | Not needed |
| Artifacts, several servers | S3-compatible storage, through the server | Yes |
| Build and job state | PostgreSQL | Yes |
| Build logs | PostgreSQL (`jobs.logs` already exists), with a size limit | Yes |

- **Why:** any replica must be able to serve any artifact or log. Uploading
  through the server keeps storage credentials away from builds. `storage.s3`
  is already in the config (`src/config.rs:145`), though nothing uses it.
- **Order of work:** [#58] starts with a local directory and leaves room for S3.
  Until S3 exists, run one replica or use a `ReadWriteMany` volume.
- **Rejected:** a shared workspace volume. It is slow for builds, and only one
  agent ever needs the files. `ReadWriteMany` as the permanent artifact store,
  because many clusters do not offer it.

### Redis and RabbitMQ

Neither is needed. PostgreSQL holds the queue and the state, and nothing has a
measured need for a cache. Domain events stay inside the replica that made the
change; [#143] decides what happens when publishing them fails.

- **Why:** one stateful service is easier to run, back up and reason about.
- **Rejected:** Redis as the queue and RabbitMQ as the queue, since a claim must
  update PostgreSQL anyway. Either can return with an Issue that shows the need.
- The crates are handled by [#129], and the Compose service by [#151].

### Migrations

This part **works today**. `server` applies pending migrations before it starts
listening, unless `database.auto_migrate` is `false` (`src/main.rs:334-337`,
`src/config.rs:105-107`). A PostgreSQL advisory lock makes replicas that start
together take turns (`src/infrastructure/database/migrations.rs:76-83`). That
lock has not yet been tested against a real PostgreSQL server ([#121]).

- **Use `migrate` instead** when you want schema changes as a separate step: set
  `auto_migrate: false` and run it before the rollout.
- **Agents never migrate.** They have no database access.
- **Rule for authors:** during a rolling update, old replicas run against the
  new schema, so a migration must not break the previous version.
- **Rejected:** a required Kubernetes Job, an extra ordering step for a problem
  the lock already solves. Manual only, because it is easy to forget.

## 4. Diagrams

Both show the **target**. Today only the server's `/health` route, its startup
migration and PostgreSQL work. Prometheus and Grafana are left out: the server
exposes no metrics yet.

### Single node (docker-compose)

One machine, one server, one agent.

```mermaid
flowchart LR
  user["User or webhook"]
  git["Git host"]
  subgraph host["One machine (docker-compose)"]
    server["server container<br/>API, build claims, cleanup, migrations"]
    agent["agent container<br/>runs build commands"]
    pg[("postgres container<br/>state, queue, logs")]
    art[("Volume: artifacts")]
    ws[("Agent disk: workspace, cache")]
  end
  user -->|HTTP| server
  agent -->|"HTTP polling: claim, heartbeat, report"| server
  server --> pg
  server --> art
  agent --> ws
  agent -->|clone| git
```

### Distributed (Kubernetes)

Several server replicas, and any number of agents inside or outside the cluster.

```mermaid
flowchart LR
  user["User or webhook"]
  git["Git host"]
  subgraph cluster["Kubernetes cluster"]
    svc["Ingress and Service"]
    subgraph servers["Deployment: ferrous-server"]
      s1["server pod 1<br/>API, build claims, cleanup, migrations"]
      s2["server pod N<br/>same roles"]
    end
    subgraph agents["Deployment: ferrous-agent"]
      a1["agent pod 1<br/>own workspace (emptyDir)"]
      a2["agent pod N<br/>own workspace (emptyDir)"]
    end
    pg[("StatefulSet: postgres<br/>state, queue, logs")]
  end
  ext["Agent on another machine<br/>own workspace"]
  s3[("S3-compatible storage<br/>artifacts")]
  user --> svc
  a1 -->|HTTP polling| svc
  a2 -->|HTTP polling| svc
  ext -->|HTTPS polling| svc
  svc --> s1
  svc --> s2
  s1 --> pg
  s2 --> pg
  s1 --> s3
  s2 --> s3
  a1 -->|clone| git
  a2 -->|clone| git
  ext -->|clone| git
```

Agents run as a Deployment, so their number follows the build load. A DaemonSet
would tie it to the number of nodes. One Kubernetes Job per build would give the
server rights over the cluster.

## 5. Mismatches between the files and the model

### Listed in Issue #65

| # | Mismatch | Status | Evidence | Fix |
|---|---|---|---|---|
| 1 | `HEALTHCHECK` calls `curl`, which the image lacks | Open | `Dockerfile:37-41`, `Dockerfile:60-61` | [#150] |
| 2 | `/health` is not implemented | **Already fixed** | `src/presentation/api/mod.rs:12`. The probes use the same path and port (`k8s/deployment.yaml:63-74`). It always answers `OK`, without checking the database | [#155] for the database check |
| 3 | Artifact paths differ: `/app/artifacts` and `/data/artifacts` | Open, but harmless: each setup agrees with its own config | `Dockerfile:47`, `docker-compose.yml:53`, `k8s/deployment.yaml:53`, `k8s/configmap.yaml:19` | [#151] |
| 4 | PVC access mode not stated | **Already fixed** in the file: both are `ReadWriteMany`. The model needs no shared workspace, so that PVC should go | `k8s/deployment.yaml:92-93`, `k8s/deployment.yaml:104-105` | [#151] |
| 5 | Compose mounts `config.yaml` and `prometheus.yml`, which are not in the repository | Open | `docker-compose.yml:56`, `docker-compose.yml:71` | [#151] |
| 6 | `lapin` is a dependency, but no RabbitMQ is deployed | Covered by [#129]. Not deploying it is correct | `Cargo.toml:59` | [#129] |
| 7 | No agent workload in `k8s/` | Open. Compose has none either. It must wait for a working `agent start` | No such file in `k8s/`; `docker-compose.yml:3-90` | [#154] |
| 8 | The builder is `rust:1.75-slim` | Open. **It cannot build this crate** (see below) | `Dockerfile:4` | [#150] |

**Why Rust 1.75 cannot work.** `Cargo.lock` uses format version 4
(`Cargo.lock:3`), which needs Cargo 1.78. The locked `sqlx` 0.9.1
(`Cargo.lock:3807-3808`) declares `rust-version = 1.94.0`, the highest in the
lock file. `diesel` 2.4.1 declares 1.88 and edition 2024, which needs 1.85. So
the minimum is **Rust 1.94**. CI does not catch this: it tests `stable` and
`nightly` (`.github/workflows/ci.yml:20`), and the "Docker Build" job stops at
the registry login, before it builds anything ([#145]).

### Found while writing this document

| # | Mismatch | Evidence | Fix |
|---|---|---|---|
| 9 | The image cannot build, whatever the Rust version. `.dockerignore` excludes `Cargo.lock`, which the Dockerfile copies. `benches/` is excluded although `Cargo.toml` declares a benchmark. `migrations/` is never copied, although it is embedded at compile time. Once those are fixed, the cached placeholder `main.rs` can still end up in the image, because Cargo compares file times and the copied sources may be older | `.dockerignore:7`, `.dockerignore:17`, `Dockerfile:16`, `Dockerfile:19-29`, `Cargo.toml:112-114`, `src/infrastructure/database/migrations.rs:23-26` | [#150] |
| 10 | The README asks for Rust 1.75+ | `README.md:40` | [#150] |
| 11 | The server cannot start from either setup. `storage`, `git` and `agents` are required config sections. The ConfigMap has no `git`. Compose sets none of the three, and the missing `config.yaml` is ignored silently | `src/config.rs:18-27`, `src/config.rs:505`, `k8s/configmap.yaml:7-33`, `docker-compose.yml:45-51` | [#151] |
| 12 | In Kubernetes the database password is never filled in. `$(DB_PASSWORD)` is used before `DB_PASSWORD` is defined, and Kubernetes expands only earlier variables | `k8s/deployment.yaml:32-38` | [#151] |
| 13 | The server creates its cache directory at startup. `/data/cache` has no volume, and the image's user cannot create it under `/data` | `src/config.rs:589`, `k8s/configmap.yaml:21`, `k8s/deployment.yaml:48-55`, `Dockerfile:53` | [#151] |
| 14 | Three replicas, scaling from 2 to 10, while all state is in memory. One replica is right until [#48] and [#49] are done | `k8s/deployment.yaml:9`, `k8s/hpa.yaml:11-12` | [#151] |
| 15 | Compose runs Redis and makes the server wait for it, but nothing uses it | `docker-compose.yml:23-34`, `docker-compose.yml:60-61` | [#151] |
| 16 | The ingress limits uploads to 100 MB, but artifacts may be 500 MB | `k8s/ingress.yaml:10`, `src/config.rs:392-394` | [#151] |
| 17 | The README's `docker run` example mounts the Docker socket, which nothing uses and which gives the container control of the host. It also passes no config | `README.md:65-69` | [#151] |
| 18 | Port 9090 is published for metrics, but nothing listens on it | `Dockerfile:57`, `docker-compose.yml:44`, `k8s/service.yaml:17-20` | [#155] |
| 19 | `server --host` and `--port` are ignored; only the config counts | `src/main.rs:35-43`, `src/main.rs:272-274` | [#155] |
| 20 | The server has no shutdown handling, although it logs "shut down gracefully". As the container's main process it ignores `SIGTERM`, so it is killed after the grace period | `src/main.rs:352-354`, `Dockerfile:68` | [#155] |

Rows 9 and 11 to 13 come from reading the files. No image was built and no
cluster was used.

### Follow-ups

| Follow-up | Scope | Depends on |
|---|---|---|
| [#150] | Make the Docker image build and pass its health check | — |
| [#151] | Make Compose and `k8s/` start today's server | [#150] |
| [#152] | Specify the agent protocol, and align the spec with this document | — |
| [#153] | Atomic build claim, lost-agent handling and build log storage | [#48], [#49], [#152] |
| [#154] | Agent workloads for Compose and `k8s/` | [#55], [#151], [#153] |
| [#155] | Server process: flags, shutdown, readiness and metrics | — |

## 6. Where the spec disagrees

This document records the newer decision. [#152] updates the spec.

| Spec | Says | This document |
|---|---|---|
| `spec/01-architecture.md:417-429` | Standalone mode has agents inside the server | A separate agent process |
| `spec/01-architecture.md:477-478` | Kubernetes agents are a DaemonSet or Jobs | A Deployment |
| `spec/01-architecture.md:255`, `spec/01-architecture.md:297`, `spec/01-architecture.md:485`, `spec/01-architecture.md:548-557`, `spec/01-architecture.md:640` | Redis for caching, and Redis or RabbitMQ as the queue | Neither |
| `spec/05-events.md:332`, `spec/05-events.md:376`, `spec/06-packages.md:400-428` | A message queue is planned for events and tasks | Not planned |
| `spec/01-architecture.md:515`, `spec/02-domain-model.md:288-289` | Jobs are assigned to agents, and capacity counts jobs | Builds are claimed, and capacity counts builds |
| `spec/03-api-specification.md:499-546` | Agent endpoints for administrators only | Also register, heartbeat, claim and report |
| `spec/02-domain-model.md:499` | Agents are matched by label | Any agent can take any build at first. The pipeline format has no field to ask for a label (`src/domain/value_objects/pipeline_config.rs:62-109`) |

[#48]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/48
[#49]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/49
[#53]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/53
[#54]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/54
[#55]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/55
[#56]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/56
[#57]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/57
[#58]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/58
[#121]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/121
[#129]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/129
[#143]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/143
[#145]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/145
[#150]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/150
[#151]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/151
[#152]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/152
[#153]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/153
[#154]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/154
[#155]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/155
[#156]: https://github.com/FerrousCiCdOrg/ferrous-ci-cd/issues/156
