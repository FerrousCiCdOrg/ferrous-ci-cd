//! Build use cases (spec 03, "Builds"; #51).
//!
//! [`BuildUseCases`] turns request DTOs into calls of the domain
//! [`BuildService`] and its results back into DTOs. Clients trigger, read and
//! cancel builds; [`BuildUseCases::start`], [`BuildUseCases::succeed`] and
//! [`BuildUseCases::fail`] are for the execution backend that runs them.
//!
//! As in [`super::pipeline`], IDs are taken as strings and a malformed one is a
//! [`crate::Error::Validation`]. Which status may follow which is decided by the
//! domain; a change it does not allow is a [`crate::Error::Conflict`].

use crate::application::dto::build::{
    BuildDetailsDto, BuildDto, BuildListDto, ListBuildsQuery, TriggerBuildRequest,
};
use crate::domain::build_logs::BuildLogReader;
use crate::domain::entities::build::BuildTrigger;
use crate::domain::repositories::build::{BuildQueryOptions, BuildSortField};
use crate::domain::services::{build::BuildService, pipeline::PipelineService};
use crate::domain::value_objects::{
    agent_id::AgentId, build_id::BuildId, pipeline_id::PipelineId, project_id::ProjectId,
    user_id::UserId,
};
use crate::{Error, Result};
use std::sync::Arc;

/// Builds per page if the client does not say.
const DEFAULT_PAGE_SIZE: u32 = 20;

/// Most builds a client can ask for at once.
const MAX_PAGE_SIZE: u32 = 100;

/// Trigger, read, cancel and run builds.
#[derive(Clone)]
pub struct BuildUseCases {
    builds: Arc<BuildService>,
    pipelines: Arc<PipelineService>,
    logs: Arc<dyn BuildLogReader>,
}

impl BuildUseCases {
    /// Use cases over the given domain services and log reader.
    pub fn new(
        builds: Arc<BuildService>,
        pipelines: Arc<PipelineService>,
        logs: Arc<dyn BuildLogReader>,
    ) -> Self {
        Self {
            builds,
            pipelines,
            logs,
        }
    }

    /// Trigger a build of a project's pipeline on behalf of a user.
    ///
    /// `user_id` is the authenticated user; it is recorded as the trigger and
    /// not checked to exist.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Validation`] if an ID is malformed or the branch or
    /// commit SHA is blank, [`crate::Error::NotFound`] if the project has no
    /// such pipeline, [`crate::Error::Conflict`] if the pipeline is disabled;
    /// nothing is saved then. Repository and event publisher errors.
    pub async fn trigger(
        &self,
        project_id: &str,
        user_id: &str,
        request: TriggerBuildRequest,
    ) -> Result<BuildDetailsDto> {
        let project_id = parse_id("project", project_id, ProjectId::parse)?;
        let user_id = parse_id("user", user_id, UserId::parse)?;
        let pipeline_id = parse_id("pipeline", &request.pipeline_id, PipelineId::parse)?;

        let pipeline = self.pipelines.get_pipeline(&pipeline_id).await?;
        if pipeline.project_id() != &project_id {
            // The same error as for a missing one, so that a client learns
            // nothing about other projects.
            return Err(Error::not_found("Pipeline not found"));
        }
        if !pipeline.is_enabled() {
            return Err(Error::conflict(format!(
                "Pipeline {pipeline_id} is disabled"
            )));
        }

        let build = self
            .builds
            .create_build_with_parameters(
                pipeline_id,
                project_id,
                request.commit_sha,
                request.branch,
                BuildTrigger::Manual {
                    user_id: user_id.to_string(),
                },
                request.parameters,
            )
            .await?;
        Ok((&build).into())
    }

    /// Get one build with its details.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Validation`] if the ID is malformed,
    /// [`crate::Error::NotFound`] if it does not exist. Repository errors.
    pub async fn get(&self, build_id: &str) -> Result<BuildDetailsDto> {
        let build = self.builds.get_build(&parse_build_id(build_id)?).await?;
        Ok((&build).into())
    }

    /// List one page of a project's builds, newest first. A project without
    /// builds, an unknown one, or a page past the end gives an empty list.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Validation`] if an ID is malformed, the page is 0 or the
    /// limit is not between 1 and 100. Repository errors.
    pub async fn list(&self, project_id: &str, query: ListBuildsQuery) -> Result<BuildListDto> {
        let project_id = parse_id("project", project_id, ProjectId::parse)?;
        let pipeline_id = query
            .pipeline_id
            .map(|id| parse_id("pipeline", &id, PipelineId::parse))
            .transpose()?;

        let page = query.page.unwrap_or(1);
        if page == 0 {
            return Err(Error::validation("Page numbers start at 1"));
        }
        let limit = query.limit.unwrap_or(DEFAULT_PAGE_SIZE);
        if !(1..=MAX_PAGE_SIZE).contains(&limit) {
            return Err(Error::validation(format!(
                "The limit must be between 1 and {MAX_PAGE_SIZE}, not {limit}"
            )));
        }
        let page_size = limit as usize;

        let (builds, total) = self
            .builds
            .query_builds(BuildQueryOptions {
                project_id: Some(project_id),
                pipeline_id,
                status: query.status.map(Into::into),
                branch: query.branch,
                limit: Some(page_size),
                offset: Some((page as usize - 1).saturating_mul(page_size)),
                sort_by: BuildSortField::CreatedAt,
                sort_desc: true,
            })
            .await?;
        Ok(BuildListDto {
            builds: builds.iter().map(BuildDto::from).collect(),
            total,
            page,
            limit,
        })
    }

    /// Cancel a pending or running build.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Validation`] if the ID is malformed,
    /// [`crate::Error::NotFound`] if the build does not exist,
    /// [`crate::Error::Conflict`] if its status does not allow the change;
    /// nothing is saved or published then. Repository and event publisher
    /// errors.
    pub async fn cancel(&self, build_id: &str) -> Result<BuildDetailsDto> {
        let build = self.builds.cancel_build(&parse_build_id(build_id)?).await?;
        Ok((&build).into())
    }

    /// Get the log of a build so far, as text; empty if it has written none.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Validation`] if the ID is malformed,
    /// [`crate::Error::NotFound`] if the build does not exist. Repository and
    /// log reader errors.
    pub async fn logs(&self, build_id: &str) -> Result<String> {
        let build = self.builds.get_build(&parse_build_id(build_id)?).await?;
        self.logs.read(build.id()).await
    }

    /// Record that a pending build started on an agent. The agent is not
    /// checked to exist.
    ///
    /// # Errors
    ///
    /// As [`Self::cancel`].
    pub async fn start(&self, build_id: &str, agent_id: &str) -> Result<BuildDetailsDto> {
        let build_id = parse_build_id(build_id)?;
        let agent_id = parse_id("agent", agent_id, AgentId::parse)?;
        let build = self.builds.start_build(&build_id, agent_id).await?;
        Ok((&build).into())
    }

    /// Record that a running build succeeded.
    ///
    /// # Errors
    ///
    /// As [`Self::cancel`].
    pub async fn succeed(&self, build_id: &str) -> Result<BuildDetailsDto> {
        let build_id = parse_build_id(build_id)?;
        let build = self.builds.complete_build(&build_id).await?;
        Ok((&build).into())
    }

    /// Record that a running build failed, and why.
    ///
    /// Clients can read `error_message`, so it must not contain secrets.
    ///
    /// # Errors
    ///
    /// As [`Self::cancel`].
    pub async fn fail(&self, build_id: &str, error_message: String) -> Result<BuildDetailsDto> {
        let build_id = parse_build_id(build_id)?;
        let build = self.builds.fail_build(&build_id, error_message).await?;
        Ok((&build).into())
    }
}

fn parse_build_id(id: &str) -> Result<BuildId> {
    parse_id("build", id, BuildId::parse)
}

fn parse_id<T, E: std::fmt::Display>(
    kind: &str,
    id: &str,
    parse: impl FnOnce(&str) -> std::result::Result<T, E>,
) -> Result<T> {
    parse(id).map_err(|error| Error::validation(format!("Invalid {kind} ID '{id}': {error}")))
}

#[cfg(test)]
mod tests {
    //! The repositories and the log reader are mocked here, so that this layer
    //! names no infrastructure. `tests/build_use_case_tests.rs` runs whole
    //! lifecycles on the in-memory repositories.

    use super::*;
    use crate::application::dto::build::{BuildStatusDto, BuildTriggerDto};
    use crate::domain::entities::{build::Build, pipeline::Pipeline};
    use crate::domain::events::InMemoryEventPublisher;
    use crate::domain::repositories::{build::BuildRepository, pipeline::PipelineRepository};
    use crate::domain::value_objects::build_status::BuildStatus;
    use crate::domain::value_objects::pipeline_config::{Job, PipelineConfig, Stage, Trigger};
    use mockall::mock;
    use std::collections::HashMap;

    mock! {
        Builds {}

        #[async_trait::async_trait]
        impl BuildRepository for Builds {
            async fn save(&self, build: &Build) -> Result<()>;
            async fn find_by_id(&self, id: &BuildId) -> Result<Option<Build>>;
            async fn find_by_pipeline(&self, pipeline_id: &PipelineId) -> Result<Vec<Build>>;
            async fn find_by_project(&self, project_id: &ProjectId) -> Result<Vec<Build>>;
            async fn query(&self, options: BuildQueryOptions) -> Result<Vec<Build>>;
            async fn count(&self, options: &BuildQueryOptions) -> Result<u64>;
            async fn find_running(&self) -> Result<Vec<Build>>;
            async fn next_build_number(&self, pipeline_id: &PipelineId) -> Result<u64>;
            async fn update(&self, build: &Build) -> Result<()>;
            async fn delete(&self, id: &BuildId) -> Result<()>;
            async fn count_by_status(&self, status: &BuildStatus) -> Result<u64>;
        }
    }

    mock! {
        Pipelines {}

        #[async_trait::async_trait]
        impl PipelineRepository for Pipelines {
            async fn save(&self, pipeline: &Pipeline) -> Result<()>;
            async fn find_by_id(&self, id: &PipelineId) -> Result<Option<Pipeline>>;
            async fn find_by_project(&self, project_id: &ProjectId) -> Result<Vec<Pipeline>>;
            async fn find_enabled_by_project(&self, project_id: &ProjectId) -> Result<Vec<Pipeline>>;
            async fn find_all(&self) -> Result<Vec<Pipeline>>;
            async fn update(&self, pipeline: &Pipeline) -> Result<()>;
            async fn delete(&self, id: &PipelineId) -> Result<()>;
            async fn exists(&self, id: &PipelineId) -> Result<bool>;
        }
    }

    mock! {
        Logs {}

        #[async_trait::async_trait]
        impl BuildLogReader for Logs {
            async fn read(&self, build_id: &BuildId) -> Result<String>;
        }
    }

    // A mock without expectations panics when called, so the tests below that
    // set none for `save` / `update` also show that nothing is saved.

    fn use_cases(builds: MockBuilds, pipelines: MockPipelines, logs: MockLogs) -> BuildUseCases {
        let publisher = Arc::new(InMemoryEventPublisher::new());
        BuildUseCases::new(
            Arc::new(BuildService::new(Arc::new(builds), publisher.clone())),
            Arc::new(PipelineService::new(Arc::new(pipelines), publisher)),
            Arc::new(logs),
        )
    }

    fn build_use_cases(builds: MockBuilds) -> BuildUseCases {
        use_cases(builds, MockPipelines::new(), MockLogs::new())
    }

    fn pipeline() -> Pipeline {
        let mut job = Job::new("compile".to_string());
        job.add_command("cargo build".to_string());
        let config = PipelineConfig::new(
            vec![Stage::new("build".to_string(), vec![job])],
            vec![Trigger::Manual],
        );
        Pipeline::new(ProjectId::new(), "ci".to_string(), config)
    }

    fn storing(pipeline: Option<Pipeline>) -> MockPipelines {
        let mut pipelines = MockPipelines::new();
        pipelines
            .expect_find_by_id()
            .returning(move |_| Ok(pipeline.clone()));
        pipelines
    }

    fn build() -> Build {
        Build::new(
            PipelineId::new(),
            ProjectId::new(),
            7,
            "abc123".to_string(),
            "main".to_string(),
            BuildTrigger::Push,
        )
    }

    fn request(pipeline_id: &PipelineId) -> TriggerBuildRequest {
        TriggerBuildRequest {
            pipeline_id: pipeline_id.to_string(),
            branch: "main".to_string(),
            commit_sha: "abc123".to_string(),
            parameters: HashMap::from([("VERSION".to_string(), "1.0.0".to_string())]),
        }
    }

    #[tokio::test]
    async fn trigger_saves_and_returns_a_pending_build() {
        let pipeline = pipeline();
        let user_id = UserId::new();
        let mut builds = MockBuilds::new();
        builds.expect_next_build_number().returning(|_| Ok(3));
        builds
            .expect_save()
            .withf(|saved| saved.number() == 3 && saved.parameters()["VERSION"] == "1.0.0")
            .times(1)
            .returning(|_| Ok(()));

        let triggered = use_cases(builds, storing(Some(pipeline.clone())), MockLogs::new())
            .trigger(
                &pipeline.project_id().to_string(),
                &user_id.to_string(),
                request(pipeline.id()),
            )
            .await
            .unwrap();

        assert_eq!(triggered.build.pipeline_id, pipeline.id().to_string());
        assert_eq!(
            triggered.build.project_id,
            pipeline.project_id().to_string()
        );
        assert_eq!(triggered.build.number, 3);
        assert_eq!(triggered.build.status, BuildStatusDto::Pending);
        assert_eq!(triggered.build.branch, "main");
        assert_eq!(triggered.build.commit_sha, "abc123");
        assert_eq!(triggered.parameters["VERSION"], "1.0.0");
        assert_eq!(
            triggered.build.trigger,
            BuildTriggerDto::Manual {
                user_id: user_id.to_string()
            }
        );
    }

    #[tokio::test]
    async fn trigger_rejects_a_missing_foreign_or_disabled_pipeline() {
        let own = pipeline();
        let mut disabled = own.clone();
        disabled.disable();
        let own_project = own.project_id().to_string();
        let other_project = ProjectId::new().to_string();

        let cases = [
            (None, &own_project, 404),
            (Some(own.clone()), &other_project, 404),
            (Some(disabled), &own_project, 409),
        ];
        for (stored, project_id, status) in cases {
            let error = use_cases(MockBuilds::new(), storing(stored), MockLogs::new())
                .trigger(project_id, &UserId::new().to_string(), request(own.id()))
                .await
                .unwrap_err();
            assert_eq!(error.status_code(), status, "{error:?}");
            if status == 404 {
                // One message for both, so that a client cannot tell that the
                // pipeline exists in another project.
                assert_eq!(error.to_string(), "Not found: Pipeline not found");
            }
        }
    }

    #[tokio::test]
    async fn trigger_rejects_a_blank_branch_or_commit() {
        let pipeline = pipeline();
        for (branch, commit_sha) in [("", "abc123"), (" ", "abc123"), ("main", ""), ("main", " ")] {
            let mut builds = MockBuilds::new();
            builds.expect_next_build_number().returning(|_| Ok(1));

            let error = use_cases(builds, storing(Some(pipeline.clone())), MockLogs::new())
                .trigger(
                    &pipeline.project_id().to_string(),
                    &UserId::new().to_string(),
                    TriggerBuildRequest {
                        branch: branch.to_string(),
                        commit_sha: commit_sha.to_string(),
                        ..request(pipeline.id())
                    },
                )
                .await
                .unwrap_err();
            assert!(matches!(error, Error::Validation(_)), "{error:?}");
        }
    }

    #[tokio::test]
    async fn list_passes_filters_and_paging_to_the_repository() {
        let project_id = ProjectId::new();
        let pipeline_id = PipelineId::new();
        let (project, pipeline) = (project_id.clone(), pipeline_id.clone());
        let mut builds = MockBuilds::new();
        builds.expect_count().returning(|_| Ok(31));
        builds
            .expect_query()
            .withf(move |options| {
                options.project_id.as_ref() == Some(&project)
                    && options.pipeline_id.as_ref() == Some(&pipeline)
                    && options.status == Some(BuildStatus::Failed)
                    && options.branch.as_deref() == Some("main")
                    && options.limit == Some(10)
                    && options.offset == Some(20)
                    && options.sort_by == BuildSortField::CreatedAt
                    && options.sort_desc
            })
            .times(1)
            .returning(|_| Ok(vec![build()]));

        let list = build_use_cases(builds)
            .list(
                &project_id.to_string(),
                ListBuildsQuery {
                    status: Some(BuildStatusDto::Failed),
                    pipeline_id: Some(pipeline_id.to_string()),
                    branch: Some("main".to_string()),
                    page: Some(3),
                    limit: Some(10),
                },
            )
            .await
            .unwrap();

        assert_eq!((list.total, list.page, list.limit), (31, 3, 10));
        assert_eq!(list.builds.len(), 1);
        assert_eq!(list.builds[0].number, 7);
    }

    #[tokio::test]
    async fn list_defaults_to_the_first_twenty_builds() {
        let mut builds = MockBuilds::new();
        builds.expect_count().returning(|_| Ok(0));
        builds
            .expect_query()
            .withf(|options| options.limit == Some(20) && options.offset == Some(0))
            .times(1)
            .returning(|_| Ok(vec![]));

        let list = build_use_cases(builds)
            .list(&ProjectId::new().to_string(), ListBuildsQuery::default())
            .await
            .unwrap();

        assert_eq!((list.page, list.limit), (1, 20));
    }

    #[tokio::test]
    async fn list_rejects_pages_out_of_bounds() {
        let use_cases = build_use_cases(MockBuilds::new());
        for (page, limit) in [(0, 20), (1, 0), (1, 101), (1, u32::MAX)] {
            let error = use_cases
                .list(
                    &ProjectId::new().to_string(),
                    ListBuildsQuery {
                        page: Some(page),
                        limit: Some(limit),
                        ..ListBuildsQuery::default()
                    },
                )
                .await
                .unwrap_err();
            assert!(matches!(error, Error::Validation(_)), "{error:?}");
        }
    }

    #[tokio::test]
    async fn logs_are_read_for_the_requested_build() {
        let stored = build();
        let id = stored.id().clone();
        let expected = id.clone();
        let mut builds = MockBuilds::new();
        builds
            .expect_find_by_id()
            .returning(move |_| Ok(Some(stored.clone())));
        let mut logs = MockLogs::new();
        logs.expect_read()
            .withf(move |build_id| build_id == &expected)
            .times(1)
            .returning(|_| Ok("Starting build...\n".to_string()));

        let text = use_cases(builds, MockPipelines::new(), logs)
            .logs(&id.to_string())
            .await
            .unwrap();

        assert_eq!(text, "Starting build...\n");
    }

    #[tokio::test]
    async fn an_unknown_build_is_not_found() {
        let mut builds = MockBuilds::new();
        builds.expect_find_by_id().returning(|_| Ok(None));
        // The log reader has no expectations: it is not asked.
        let use_cases = build_use_cases(builds);
        let id = BuildId::new().to_string();

        let errors = [
            use_cases.get(&id).await.err(),
            use_cases.logs(&id).await.err(),
            use_cases.cancel(&id).await.err(),
            use_cases
                .start(&id, &AgentId::new().to_string())
                .await
                .err(),
            use_cases.succeed(&id).await.err(),
            use_cases.fail(&id, "broken".to_string()).await.err(),
        ];

        for error in errors {
            assert!(matches!(error, Some(Error::NotFound(_))), "{error:?}");
        }
    }

    #[tokio::test]
    async fn malformed_ids_are_validation_errors() {
        let use_cases = build_use_cases(MockBuilds::new());
        let bad = "not-a-uuid";
        let good = BuildId::new().to_string();
        let bad_pipeline = TriggerBuildRequest {
            pipeline_id: bad.to_string(),
            ..request(&PipelineId::new())
        };
        let bad_filter = ListBuildsQuery {
            pipeline_id: Some(bad.to_string()),
            ..ListBuildsQuery::default()
        };

        let errors = [
            use_cases
                .trigger(bad, &good, request(&PipelineId::new()))
                .await
                .err(),
            use_cases
                .trigger(&good, bad, request(&PipelineId::new()))
                .await
                .err(),
            use_cases.trigger(&good, &good, bad_pipeline).await.err(),
            use_cases.get(bad).await.err(),
            use_cases.list(bad, ListBuildsQuery::default()).await.err(),
            use_cases.list(&good, bad_filter).await.err(),
            use_cases.cancel(bad).await.err(),
            use_cases.logs(bad).await.err(),
            use_cases.start(bad, &good).await.err(),
            use_cases.start(&good, bad).await.err(),
            use_cases.succeed(bad).await.err(),
            use_cases.fail(bad, "broken".to_string()).await.err(),
        ];

        for error in errors {
            assert!(matches!(error, Some(Error::Validation(_))), "{error:?}");
        }
    }
}
