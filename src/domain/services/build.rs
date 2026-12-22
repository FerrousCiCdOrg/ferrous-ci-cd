//! Build domain service

use crate::domain::entities::build::{Build, BuildTrigger};
use crate::domain::events::EventPublisher;
use crate::domain::repositories::build::{BuildQueryOptions, BuildRepository};
use crate::domain::value_objects::{
    agent_id::AgentId, build_id::BuildId, pipeline_id::PipelineId, project_id::ProjectId,
};
use std::collections::HashMap;
use std::sync::Arc;

/// Build service
pub struct BuildService {
    repository: Arc<dyn BuildRepository>,
    event_publisher: Arc<dyn EventPublisher>,
}

impl BuildService {
    /// Create a new build service
    pub fn new(
        repository: Arc<dyn BuildRepository>,
        event_publisher: Arc<dyn EventPublisher>,
    ) -> Self {
        Self {
            repository,
            event_publisher,
        }
    }

    /// Create a new build without parameters
    ///
    /// # Errors
    ///
    /// As [`Self::create_build_with_parameters`].
    pub async fn create_build(
        &self,
        pipeline_id: PipelineId,
        project_id: ProjectId,
        commit_sha: String,
        branch: String,
        trigger: BuildTrigger,
    ) -> crate::Result<Build> {
        self.create_build_with_parameters(
            pipeline_id,
            project_id,
            commit_sha,
            branch,
            trigger,
            HashMap::new(),
        )
        .await
    }

    /// Create a new build with parameters
    ///
    /// # Errors
    ///
    /// [`crate::Error::Validation`] if the branch or commit SHA is blank;
    /// nothing is saved then. Repository and event publisher errors.
    pub async fn create_build_with_parameters(
        &self,
        pipeline_id: PipelineId,
        project_id: ProjectId,
        commit_sha: String,
        branch: String,
        trigger: BuildTrigger,
        parameters: HashMap<String, String>,
    ) -> crate::Result<Build> {
        // Get next build number
        let number = self.repository.next_build_number(&pipeline_id).await?;

        // Create build
        let mut build = Build::new(pipeline_id, project_id, number, commit_sha, branch, trigger)
            .with_parameters(parameters);
        build.validate()?;

        // Take the events first, so that the stored build does not carry them
        // and a later update does not publish them again
        let events = build.take_events();

        // Save build
        self.repository.save(&build).await?;

        // Publish events
        self.event_publisher.publish_batch(events).await?;

        Ok(build)
    }

    /// Start a build on an agent
    ///
    /// # Errors
    ///
    /// As [`Self::cancel_build`].
    pub async fn start_build(&self, build_id: &BuildId, agent_id: AgentId) -> crate::Result<Build> {
        self.change_build(build_id, |build| build.start(agent_id))
            .await
    }

    /// Complete a build successfully
    ///
    /// # Errors
    ///
    /// As [`Self::cancel_build`].
    pub async fn complete_build(&self, build_id: &BuildId) -> crate::Result<Build> {
        self.change_build(build_id, Build::succeed).await
    }

    /// Fail a build
    ///
    /// # Errors
    ///
    /// As [`Self::cancel_build`].
    pub async fn fail_build(
        &self,
        build_id: &BuildId,
        error_message: String,
    ) -> crate::Result<Build> {
        self.change_build(build_id, |build| build.fail(error_message))
            .await
    }

    /// Cancel a build
    ///
    /// # Errors
    ///
    /// [`crate::Error::NotFound`] if the build does not exist, or
    /// [`crate::Error::Conflict`] if its status does not allow the change;
    /// nothing is saved or published then. Repository and event publisher
    /// errors.
    pub async fn cancel_build(&self, build_id: &BuildId) -> crate::Result<Build> {
        self.change_build(build_id, Build::cancel).await
    }

    /// Get one page of the builds that match the options, and the number of
    /// matching builds on all pages
    ///
    /// # Errors
    ///
    /// Repository errors.
    pub async fn query_builds(
        &self,
        options: BuildQueryOptions,
    ) -> crate::Result<(Vec<Build>, u64)> {
        let total = self.repository.count(&options).await?;
        let builds = self.repository.query(options).await?;
        Ok((builds, total))
    }

    /// Get a build by ID
    pub async fn get_build(&self, build_id: &BuildId) -> crate::Result<Build> {
        self.repository
            .find_by_id(build_id)
            .await?
            .ok_or_else(|| crate::Error::not_found("Build not found"))
    }

    /// Get builds for a pipeline
    pub async fn get_pipeline_builds(&self, pipeline_id: &PipelineId) -> crate::Result<Vec<Build>> {
        self.repository.find_by_pipeline(pipeline_id).await
    }

    /// Get running builds
    pub async fn get_running_builds(&self) -> crate::Result<Vec<Build>> {
        self.repository.find_running().await
    }

    /// Load a build, change it, save it without its pending events, then
    /// publish them
    async fn change_build(
        &self,
        build_id: &BuildId,
        change: impl FnOnce(&mut Build) -> crate::Result<()> + Send,
    ) -> crate::Result<Build> {
        let mut build = self.get_build(build_id).await?;
        change(&mut build)?;

        let events = build.take_events();
        self.repository.update(&build).await?;
        self.event_publisher.publish_batch(events).await?;

        Ok(build)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::events::{DomainEvent, InMemoryEventPublisher};
    use crate::domain::value_objects::build_status::BuildStatus;
    use mockall::mock;

    mock! {
        Repo {}

        #[async_trait::async_trait]
        impl BuildRepository for Repo {
            async fn save(&self, build: &Build) -> crate::Result<()>;
            async fn find_by_id(&self, id: &BuildId) -> crate::Result<Option<Build>>;
            async fn find_by_pipeline(&self, pipeline_id: &PipelineId) -> crate::Result<Vec<Build>>;
            async fn find_by_project(&self, project_id: &ProjectId) -> crate::Result<Vec<Build>>;
            async fn query(&self, options: BuildQueryOptions) -> crate::Result<Vec<Build>>;
            async fn count(&self, options: &BuildQueryOptions) -> crate::Result<u64>;
            async fn find_running(&self) -> crate::Result<Vec<Build>>;
            async fn next_build_number(&self, pipeline_id: &PipelineId) -> crate::Result<u64>;
            async fn update(&self, build: &Build) -> crate::Result<()>;
            async fn delete(&self, id: &BuildId) -> crate::Result<()>;
            async fn count_by_status(&self, status: &BuildStatus) -> crate::Result<u64>;
        }
    }

    fn service(repo: MockRepo) -> (BuildService, Arc<InMemoryEventPublisher>) {
        let publisher = Arc::new(InMemoryEventPublisher::new());
        (
            BuildService::new(Arc::new(repo), publisher.clone()),
            publisher,
        )
    }

    fn stored_build() -> Build {
        let mut build = Build::new(
            PipelineId::new(),
            ProjectId::new(),
            1,
            "abc123".to_string(),
            "main".to_string(),
            BuildTrigger::Push,
        );
        build.take_events();
        build
    }

    #[tokio::test]
    async fn test_saved_builds_carry_no_pending_events() {
        let stored = stored_build();
        let id = stored.id().clone();
        let mut repo = MockRepo::new();
        repo.expect_next_build_number().returning(|_| Ok(1));
        repo.expect_save()
            .withf(|build| build.clone().take_events().is_empty())
            .times(1)
            .returning(|_| Ok(()));
        repo.expect_find_by_id()
            .returning(move |_| Ok(Some(stored.clone())));
        repo.expect_update()
            .withf(|build| build.clone().take_events().is_empty())
            .times(1)
            .returning(|_| Ok(()));
        let (service, publisher) = service(repo);

        service
            .create_build(
                PipelineId::new(),
                ProjectId::new(),
                "abc123".to_string(),
                "main".to_string(),
                BuildTrigger::Push,
            )
            .await
            .unwrap();
        service.start_build(&id, AgentId::new()).await.unwrap();

        let events = publisher.get_events().await;
        let types: Vec<_> = events.iter().map(DomainEvent::event_type).collect();
        assert_eq!(types, ["build.created", "build.started"]);
    }

    #[tokio::test]
    async fn test_failed_save_publishes_nothing() {
        let mut repo = MockRepo::new();
        repo.expect_next_build_number().returning(|_| Ok(1));
        repo.expect_save()
            .times(1)
            .returning(|_| Err(crate::Error::repository("disk full")));
        let (service, publisher) = service(repo);

        let error = service
            .create_build(
                PipelineId::new(),
                ProjectId::new(),
                "abc123".to_string(),
                "main".to_string(),
                BuildTrigger::Push,
            )
            .await
            .unwrap_err();

        assert!(matches!(error, crate::Error::Repository(_)), "{error:?}");
        assert_eq!(publisher.get_events().await, []);
    }

    #[tokio::test]
    async fn test_failed_update_publishes_nothing() {
        let stored = stored_build();
        let id = stored.id().clone();
        let mut repo = MockRepo::new();
        repo.expect_find_by_id()
            .returning(move |_| Ok(Some(stored.clone())));
        repo.expect_update()
            .times(1)
            .returning(|_| Err(crate::Error::repository("disk full")));
        let (service, publisher) = service(repo);

        let error = service.cancel_build(&id).await.unwrap_err();

        assert!(matches!(error, crate::Error::Repository(_)), "{error:?}");
        assert_eq!(publisher.get_events().await, []);
    }
}
