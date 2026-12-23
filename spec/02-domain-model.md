# Domain Model Specification

## Overview

This document provides a detailed description of the domain model for the Ferrous CI/CD system. The design is centered on business logic, following Domain-Driven Design (DDD) principles.

## Aggregates

### Pipeline Aggregate

**Aggregate Root**: `Pipeline`

The pipeline represents a CI/CD pipeline definition as an aggregate root.

#### Entity Structure

```rust
Pipeline {
    id: PipelineId,
    project_id: ProjectId,
    name: String,
    description: Option<String>,
    config: PipelineConfig,
    enabled: bool,
    version: u32,
    tags: Vec<String>,
    environment: HashMap<String, String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    events: Vec<DomainEvent>
}
```

#### Main Methods

- `new(project_id, name, config)`: Creates a new pipeline
- `with_description(description)`: Sets the description of a new pipeline
- `update_details(name, description)`: Changes the name and description (version is unchanged)
- `update_config(config)`: Updates pipeline configuration (version is incremented)
- `enable()`: Enables the pipeline
- `disable()`: Disables the pipeline
- `add_tag(tag)`: Adds a tag
- `remove_tag(tag)`: Removes a tag
- `set_environment_variable(key, value)`: Sets an environment variable
- `validate()`: Validates the pipeline

#### Business Rules

1. Pipeline name must not be empty
2. Pipeline name must be 255 characters or less
3. Pipeline configuration must be valid
4. Version is incremented when configuration is updated

#### Domain Events

- `PipelineCreated`: When pipeline is created
- `PipelineConfigUpdated`: When configuration is updated
- `PipelineEnabled`: When pipeline is enabled
- `PipelineDisabled`: When pipeline is disabled

### Build Aggregate

**Aggregate Root**: `Build`

A build represents an execution instance of a pipeline.

#### Entity Structure

```rust
Build {
    id: BuildId,
    pipeline_id: PipelineId,
    project_id: ProjectId,
    number: u64,
    status: BuildStatus,
    commit_sha: String,
    branch: String,
    commit_message: Option<String>,
    commit_author: Option<String>,
    agent_id: Option<AgentId>,
    parameters: HashMap<String, String>,
    environment: HashMap<String, String>,
    started_at: Option<DateTime<Utc>>,
    completed_at: Option<DateTime<Utc>>,
    trigger: BuildTrigger,
    logs_url: Option<String>,
    artifacts: Vec<String>,
    error_message: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    events: Vec<DomainEvent>
}
```

#### Build Trigger

```rust
enum BuildTrigger {
    Manual { user_id: String },
    Push,
    PullRequest { pr_number: u32 },
    Schedule { cron: String },
    Api { token: String },
    Webhook { source: String },
}
```

#### State Machine

```
Pending ─→ Running ─→ Success
   │          ├─────→ Failed
   └──────────┴─────→ Cancelled
```

| From | Allowed next status |
| --- | --- |
| Pending | Running, Cancelled |
| Running | Success, Failed, Cancelled |
| Success, Failed, Cancelled | none |

`BuildStatus::can_transition_to` is the only definition of these transitions.
Any other change is a conflict error; it leaves the build as it was and
publishes no event.

#### Business Rules

1. Builds start in Pending state
2. Only Running builds can succeed or fail
3. Completed builds (Success/Failed) cannot be cancelled, and a cancelled build
   cannot be cancelled again
4. Build numbers are assigned sequentially per pipeline
5. The branch and the commit SHA cannot be blank
6. The token of an `Api` trigger is a credential: it never appears in API
   responses, logs or error messages

#### Build Logs

Logs are not part of the aggregate. They are read through a port, which the
execution backend's log storage is to implement:

```rust
#[async_trait]
trait BuildLogReader: Send + Sync {
    // The log so far, as text; empty if the build has written nothing
    async fn read(&self, build_id: &BuildId) -> Result<String>;
}
```

#### Domain Events

- `BuildCreated`: When build is created
- `BuildStarted`: When build starts
- `BuildCompleted`: When build completes (success or failure)
- `BuildCancelled`: When build is cancelled

### Project Aggregate

**Aggregate Root**: `Project`

A project is a unit that manages repositories and pipelines.

#### Entity Structure

```rust
Project {
    id: ProjectId,
    name: String,
    description: Option<String>,
    repository_url: String,
    default_branch: String,
    visibility: ProjectVisibility,
    settings: ProjectSettings,
    metadata: HashMap<String, String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    events: Vec<DomainEvent>
}
```

#### Project Visibility

```rust
enum ProjectVisibility {
    Public,    // Public project
    Internal,  // Visible to authenticated users
    Private,   // Private project
}
```

#### Project Settings

```rust
struct ProjectSettings {
    auto_cancel: bool,                    // Auto-cancel redundant builds
    build_timeout: u64,                   // Build timeout (seconds)
    max_concurrent_builds: usize,         // Maximum concurrent builds
    pr_builds_enabled: bool,             // Enable PR builds
    protected_branches: Vec<String>,      // Protected branches
}
```

#### Business Rules

1. Project name must not be blank or start or end with whitespace, and must be
   unique among projects. Names are compared exactly; a project may be renamed to
   its own name
2. Repository URL must be allowed (see below)
3. Default branch must not be blank
4. An update changes only the given values. All of them are validated before
   anything is saved
5. Deleting a project deletes its pipelines and builds, with every repository
   implementation; a running build does not prevent it. The project itself is
   deleted last, so a deletion that failed can be repeated

The rules hold for creation and for every update.

#### Repository URL

Every reader of a project sees its repository URL, so the URL must not contain a
credential. Allowed are:

- `https`, `http`, `ssh` and `git` URLs with a host and a path, and optionally a
  port
- the scp-like form `user@host:path`

Rejected are:

- blank URLs, and URLs with whitespace or control characters, also
  percent-encoded control characters (`%0A`)
- URLs, hosts, user names and scp-like paths that start with `-`, which Git or
  SSH could read as an option
- every other scheme, such as `file`, remote helpers (`ext::`) and local paths
- a password, and in `https`, `http` and `git` URLs any user name, because it may
  be a token (`https://<token>@host/path`)
- queries and fragments, which may contain a token too

Hosts are ASCII names, IPv4 addresses or IPv6 addresses in brackets; an
internationalized name is given in its `xn--` form. The error message never
repeats any part of a rejected URL. A secret in the path of a URL cannot be
recognized.

#### Domain Events

- `ProjectCreated`: When project is created

### Agent Aggregate

**Aggregate Root**: `Agent`

An agent is a worker node that executes builds.

#### Entity Structure

```rust
Agent {
    id: AgentId,
    name: String,
    description: Option<String>,
    status: AgentStatus,
    labels: HashMap<String, String>,
    max_concurrent_jobs: usize,
    current_jobs: usize,
    platform: AgentPlatform,
    last_heartbeat: DateTime<Utc>,
    ip_address: Option<String>,
    version: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    events: Vec<DomainEvent>
}
```

#### Agent Status

```rust
enum AgentStatus {
    Online,        // Online and available
    Busy,          // Busy state
    Offline,       // Offline
    Maintenance,   // Maintenance mode
    Disconnected,  // Disconnected
}
```

#### Business Rules

1. Agents can accept jobs up to max_concurrent_jobs
2. Jobs can only be accepted when Online and current_jobs < max_concurrent_jobs
3. Agents are considered unresponsive if heartbeat is missing for a certain period

#### Domain Events

- `AgentRegistered`: When agent is registered
- `AgentDisconnected`: When agent is disconnected

### User Aggregate

**Aggregate Root**: `User`

A user represents a system user.

#### User Roles

```rust
enum UserRole {
    Admin,      // Administrator (full access)
    Developer,  // Developer (build and deploy permissions)
    Viewer,     // Viewer (read-only access)
    Service,    // Service account (for API access)
}
```

#### Domain Events

- `UserCreated`: When user is created
- `UserPasswordChanged`: When password is changed
- `UserDeactivated`: When user is deactivated

## Value Objects

### ID Value Objects

All IDs are implemented as value objects, providing type safety.

- `PipelineId`: Pipeline ID (UUID)
- `BuildId`: Build ID (UUID)
- `ProjectId`: Project ID (UUID)
- `AgentId`: Agent ID (UUID)
- `UserId`: User ID (UUID)

### BuildStatus

```rust
enum BuildStatus {
    Pending,    // Waiting to start
    Running,    // Running
    Success,    // Success
    Failed,     // Failed
    Cancelled,  // Cancelled
}
```

### PipelineConfig

A value object representing pipeline execution configuration.

#### Structure

```rust
struct PipelineConfig {
    version: String,
    stages: Vec<Stage>,
    triggers: Vec<Trigger>,
    environment: HashMap<String, String>,
    notifications: Option<NotificationConfig>,
}
```

#### Stage

```rust
struct Stage {
    name: String,
    jobs: Vec<Job>,
    parallel: bool,              // Whether to run jobs in parallel
    when: Option<WhenCondition>, // Execution conditions
}
```

#### Job

```rust
struct Job {
    name: String,
    image: Option<String>,                    // Docker image
    commands: Vec<String>,                     // Commands to execute
    environment: HashMap<String, String>,      // Environment variables
    working_directory: Option<String>,        // Working directory
    timeout: Option<u64>,                     // Timeout (seconds)
    retry: Option<u32>,                       // Retry count
    artifacts: Option<ArtifactConfig>,       // Artifact configuration
    cache: Option<CacheConfig>,               // Cache configuration
    needs: Vec<String>,                       // Dependent jobs
    when: Option<WhenCondition>,              // Execution conditions
}
```

#### Trigger

```rust
enum Trigger {
    Push { branches: Vec<String> },
    PullRequest { branches: Vec<String> },
    Schedule { cron: String },
    Manual,
    Tag { patterns: Vec<String> },
}
```

## Repository Interfaces

### PipelineRepository

```rust
#[async_trait]
trait PipelineRepository: Send + Sync {
    async fn save(&self, pipeline: &mut Pipeline) -> Result<()>;
    async fn find_by_id(&self, id: &PipelineId) -> Result<Option<Pipeline>>;
    async fn find_by_project_id(&self, project_id: &ProjectId) -> Result<Vec<Pipeline>>;
    async fn delete(&self, id: &PipelineId) -> Result<()>;
}
```

### BuildRepository

```rust
#[async_trait]
trait BuildRepository: Send + Sync {
    async fn save(&self, build: &Build) -> Result<()>;
    async fn find_by_id(&self, id: &BuildId) -> Result<Option<Build>>;
    async fn find_by_pipeline(&self, pipeline_id: &PipelineId) -> Result<Vec<Build>>;
    async fn find_by_project(&self, project_id: &ProjectId) -> Result<Vec<Build>>;
    // One page of the builds that match all given filters
    async fn query(&self, options: BuildQueryOptions) -> Result<Vec<Build>>;
    // The number of matching builds on all pages
    async fn count(&self, options: &BuildQueryOptions) -> Result<u64>;
    async fn find_running(&self) -> Result<Vec<Build>>;
    async fn next_build_number(&self, pipeline_id: &PipelineId) -> Result<u64>;
    async fn update(&self, build: &Build) -> Result<()>;
    async fn delete(&self, id: &BuildId) -> Result<()>;
    async fn count_by_status(&self, status: &BuildStatus) -> Result<u64>;
}
```

### ProjectRepository

```rust
#[async_trait]
trait ProjectRepository: Send + Sync {
    async fn save(&self, project: &Project) -> Result<()>;
    async fn find_by_id(&self, id: &ProjectId) -> Result<Option<Project>>;
    async fn find_by_name(&self, name: &str) -> Result<Option<Project>>;
    async fn find_all(&self) -> Result<Vec<Project>>;
    async fn update(&self, project: &Project) -> Result<()>;
    async fn delete(&self, id: &ProjectId) -> Result<()>;
    async fn exists(&self, id: &ProjectId) -> Result<bool>;
    async fn name_exists(&self, name: &str) -> Result<bool>;
}
```

`find_all` promises no order. An implementation refuses to store two projects
with the same name, which also covers two simultaneous creations.

### AgentRepository

```rust
#[async_trait]
trait AgentRepository: Send + Sync {
    async fn save(&self, agent: &mut Agent) -> Result<()>;
    async fn find_by_id(&self, id: &AgentId) -> Result<Option<Agent>>;
    async fn find_available_agents(&self) -> Result<Vec<Agent>>;
    async fn find_by_label(&self, key: &str, value: &str) -> Result<Vec<Agent>>;
    async fn delete(&self, id: &AgentId) -> Result<()>;
}
```

## Domain Services

### PipelineService

Provides business logic related to pipelines.

- Pipeline configuration validation
- Pipeline executability checks
- Pipeline configuration merging

### BuildService

Provides business logic related to builds.

- Build scheduling
- Agent assignment
- Build execution management

### ProjectService

Provides business logic related to projects.

- Project creation and partial updates, with unique names
- Deletion of a project with its pipelines and builds
- Access to the pipelines of a project

### AgentService

Provides business logic related to agents.

- Agent availability checks
- Label matching
- Agent health checks

## Persisted Schema

The relational schema is defined by sqlx migrations under `migrations/postgres`
and `migrations/sqlite` (equivalent SQL per backend) and is applied by
`infrastructure::database::migrations::{run_postgres_migrations, run_sqlite_migrations}`,
or backend-agnostically by `infrastructure::database::run_migrations`, which also
accepts an optional target version (downgrades are rejected).
Applied versions are tracked in `_sqlx_migrations`, so re-running is a no-op.
The `ferrous-ci-cd migrate [--target <VERSION>]` subcommand runs them on demand,
and `server` startup runs them first when `database.auto_migrate` is `true`
(after the full configuration has been validated); both go through the
application-layer use case `application::use_cases::migration`. A run holds the
migrator's lock (a PostgreSQL advisory lock) for its whole duration, including
creating `_sqlx_migrations`, so replicas starting concurrently are serialized.

| Table       | Aggregate / entity | Notes |
|-------------|--------------------|-------|
| `users`     | `User`             | `username` and `email` are unique |
| `projects`  | `Project`          | `name` is unique (`find_by_name`); `settings` stored as JSON |
| `pipelines` | `Pipeline`         | FK `project_id` (cascade); `config`, `tags`, `environment` stored as JSON |
| `agents`    | `Agent`            | `labels` and `platform` stored as JSON |
| `builds`    | `Build`            | FK `pipeline_id`, `project_id` (cascade), `agent_id` (set null); `(pipeline_id, number)` is unique; `trigger` stored as JSON |
| `stages`    | `Stage`            | FK `build_id` (cascade) |
| `jobs`      | `Job`              | FK `build_id` (cascade), `agent_id` (set null) |
| `artifacts` | `Artifact`         | FK `build_id` (cascade) |

Maps, lists, and nested value objects use `JSONB` on PostgreSQL and JSON text on
SQLite. UUIDs and timestamps use native types on PostgreSQL and `TEXT` on SQLite.
Enum-valued columns (statuses, roles, visibility, artifact type) are `TEXT`; their
encoding is owned by the repository adapters. `Workspace` is agent-local state and
is not persisted.

Repository adapters must follow these encoding rules so both backends and all
adapters agree on the stored values:

- **Unsigned integers.** Unsigned domain fields (`Build.number`, `Job.timeout`,
  `Artifact.size`: `u64`; `Agent.max_concurrent_jobs`, `Agent.current_jobs`:
  `usize`) are stored in signed 64-bit columns (`BIGINT` on PostgreSQL,
  `INTEGER` on SQLite) guarded by `CHECK (... >= 0)`. Adapters must convert with
  checked conversions (`i64::try_from` on write, `u64::try_from` /
  `usize::try_from` on read) and return an error for out-of-range values, never
  `as` casts that silently wrap.
- **SQLite UUIDs.** UUID columns on SQLite are `TEXT` holding the lowercase
  hyphenated form (`Uuid::hyphenated()`, e.g.
  `67e55044-10b1-426f-9247-bb680e5fe0c8`). Adapters must bind UUIDs as strings,
  not as `Uuid` values: sqlx's default SQLite encoding for `Uuid` is a 16-byte
  `BLOB`, which would never compare equal to the `TEXT` keys and foreign keys.
  PostgreSQL uses the native `UUID` type and binds `Uuid` directly.
