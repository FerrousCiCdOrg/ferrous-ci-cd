//! Project domain service

use crate::domain::entities::{
    pipeline::Pipeline,
    project::{Project, ProjectChanges},
};
use crate::domain::events::EventPublisher;
use crate::domain::repositories::{
    build::BuildRepository, pipeline::PipelineRepository, project::ProjectRepository,
};
use crate::domain::value_objects::project_id::ProjectId;
use std::sync::Arc;

/// Project service
pub struct ProjectService {
    projects: Arc<dyn ProjectRepository>,
    pipelines: Arc<dyn PipelineRepository>,
    builds: Arc<dyn BuildRepository>,
    event_publisher: Arc<dyn EventPublisher>,
}

impl ProjectService {
    /// Create a new project service
    ///
    /// The pipeline and build repositories must be the ones the other services
    /// use: a project's pipelines are read, and deleted with it, through them.
    pub fn new(
        projects: Arc<dyn ProjectRepository>,
        pipelines: Arc<dyn PipelineRepository>,
        builds: Arc<dyn BuildRepository>,
        event_publisher: Arc<dyn EventPublisher>,
    ) -> Self {
        Self {
            projects,
            pipelines,
            builds,
            event_publisher,
        }
    }

    /// Save a new project and publish its `ProjectCreated`
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::Validation`] if the project is invalid, or
    /// [`crate::Error::Conflict`] if its name is taken. Nothing is saved or
    /// published in either case.
    pub async fn create_project(&self, mut project: Project) -> crate::Result<Project> {
        project.validate()?;
        self.ensure_name_is_free(&project).await?;

        // Taken first, so that the stored project does not carry them
        let events = project.take_events();
        self.projects.save(&project).await?;
        self.event_publisher.publish_batch(events).await?;

        Ok(project)
    }

    /// Change a project in one save
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::NotFound`] if the project does not exist,
    /// [`crate::Error::Validation`] if a new value is invalid, or
    /// [`crate::Error::Conflict`] if the new name is another project's.
    /// Nothing is saved in any of these cases.
    pub async fn update_project(
        &self,
        project_id: &ProjectId,
        changes: ProjectChanges,
    ) -> crate::Result<Project> {
        let mut project = self.get_project(project_id).await?;

        project.apply(changes)?;
        self.ensure_name_is_free(&project).await?;
        self.projects.update(&project).await?;

        Ok(project)
    }

    /// Delete a project with its pipelines and builds
    ///
    /// The project goes last, so that after a failure it still exists and the
    /// deletion can be repeated. This also holds for repositories that do not
    /// cascade. Running builds do not prevent it.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::NotFound`] if the project does not exist.
    pub async fn delete_project(&self, project_id: &ProjectId) -> crate::Result<()> {
        self.ensure_exists(project_id).await?;

        for build in self.builds.find_by_project(project_id).await? {
            self.builds.delete(build.id()).await?;
        }
        for pipeline in self.pipelines.find_by_project(project_id).await? {
            self.pipelines.delete(pipeline.id()).await?;
        }
        self.projects.delete(project_id).await
    }

    /// Get a project by ID
    pub async fn get_project(&self, project_id: &ProjectId) -> crate::Result<Project> {
        self.projects
            .find_by_id(project_id)
            .await?
            .ok_or_else(not_found)
    }

    /// Get a project by its exact name
    pub async fn get_project_by_name(&self, name: &str) -> crate::Result<Project> {
        self.projects
            .find_by_name(name)
            .await?
            .ok_or_else(not_found)
    }

    /// Get all projects, in no particular order
    pub async fn get_projects(&self) -> crate::Result<Vec<Project>> {
        self.projects.find_all().await
    }

    /// Get all pipelines of a project, in no particular order
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::NotFound`] if the project does not exist.
    pub async fn get_project_pipelines(
        &self,
        project_id: &ProjectId,
    ) -> crate::Result<Vec<Pipeline>> {
        self.ensure_exists(project_id).await?;
        self.pipelines.find_by_project(project_id).await
    }

    async fn ensure_exists(&self, project_id: &ProjectId) -> crate::Result<()> {
        if self.projects.exists(project_id).await? {
            Ok(())
        } else {
            Err(not_found())
        }
    }

    async fn ensure_name_is_free(&self, project: &Project) -> crate::Result<()> {
        match self.projects.find_by_name(project.name()).await? {
            Some(other) if other.id() != project.id() => Err(crate::Error::conflict(format!(
                "Project name '{}' is already taken",
                project.name()
            ))),
            _ => Ok(()),
        }
    }
}

fn not_found() -> crate::Error {
    crate::Error::not_found("Project not found")
}

/// Repository mocks, shared with the unit tests of the project use cases
#[cfg(test)]
pub(crate) mod mocks {
    use super::*;
    use crate::domain::entities::build::Build;
    use crate::domain::repositories::build::BuildQueryOptions;
    use crate::domain::value_objects::{
        build_id::BuildId, build_status::BuildStatus, pipeline_id::PipelineId,
    };
    use crate::Result;
    use mockall::mock;

    mock! {
        pub ProjectRepo {}

        #[async_trait::async_trait]
        impl ProjectRepository for ProjectRepo {
            async fn save(&self, project: &Project) -> Result<()>;
            async fn find_by_id(&self, id: &ProjectId) -> Result<Option<Project>>;
            async fn find_by_name(&self, name: &str) -> Result<Option<Project>>;
            async fn find_all(&self) -> Result<Vec<Project>>;
            async fn update(&self, project: &Project) -> Result<()>;
            async fn delete(&self, id: &ProjectId) -> Result<()>;
            async fn exists(&self, id: &ProjectId) -> Result<bool>;
            async fn name_exists(&self, name: &str) -> Result<bool>;
        }
    }

    mock! {
        pub PipelineRepo {}

        #[async_trait::async_trait]
        impl PipelineRepository for PipelineRepo {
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
        pub BuildRepo {}

        #[async_trait::async_trait]
        impl BuildRepository for BuildRepo {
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
}

#[cfg(test)]
mod tests {
    use super::mocks::{MockBuildRepo, MockPipelineRepo, MockProjectRepo};
    use super::*;
    use crate::domain::entities::build::{Build, BuildTrigger};
    use crate::domain::events::{DomainEvent, InMemoryEventPublisher};
    use crate::domain::value_objects::pipeline_config::PipelineConfig;
    use crate::Error;
    use mockall::Sequence;

    fn project(name: &str) -> Project {
        Project::new(
            name.to_string(),
            "https://example.com/app.git".to_string(),
            "main".to_string(),
        )
    }

    fn service(
        projects: MockProjectRepo,
        pipelines: MockPipelineRepo,
        builds: MockBuildRepo,
    ) -> (ProjectService, Arc<InMemoryEventPublisher>) {
        let publisher = Arc::new(InMemoryEventPublisher::new());
        let service = ProjectService::new(
            Arc::new(projects),
            Arc::new(pipelines),
            Arc::new(builds),
            publisher.clone(),
        );
        (service, publisher)
    }

    fn projects_only(projects: MockProjectRepo) -> (ProjectService, Arc<InMemoryEventPublisher>) {
        service(projects, MockPipelineRepo::new(), MockBuildRepo::new())
    }

    #[tokio::test]
    async fn create_saves_without_events_then_publishes() {
        let mut projects = MockProjectRepo::new();
        projects.expect_find_by_name().returning(|_| Ok(None));
        projects
            .expect_save()
            .withf(|project| project.clone().take_events().is_empty())
            .times(1)
            .returning(|_| Ok(()));
        let (service, publisher) = projects_only(projects);

        service.create_project(project("app")).await.unwrap();

        let events = publisher.get_events().await;
        assert!(
            matches!(&events[..], [DomainEvent::ProjectCreated { name, .. }] if name == "app"),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_save_publishes_nothing() {
        let mut projects = MockProjectRepo::new();
        projects.expect_find_by_name().returning(|_| Ok(None));
        projects
            .expect_save()
            .returning(|_| Err(Error::Repository("down".to_string())));
        let (service, publisher) = projects_only(projects);

        let result = service.create_project(project("app")).await;

        assert!(matches!(result, Err(Error::Repository(_))));
        assert_eq!(publisher.get_events().await, [] as [DomainEvent; 0]);
    }

    #[tokio::test]
    async fn a_project_may_keep_its_own_name() {
        let stored = project("app");
        let id = stored.id().clone();
        let mut projects = MockProjectRepo::new();
        let found = stored.clone();
        projects
            .expect_find_by_id()
            .returning(move |_| Ok(Some(found.clone())));
        projects
            .expect_find_by_name()
            .returning(move |_| Ok(Some(stored.clone())));
        projects.expect_update().times(1).returning(|_| Ok(()));
        let (service, _) = projects_only(projects);

        let changes = ProjectChanges {
            name: Some("app".to_string()),
            ..ProjectChanges::default()
        };
        service.update_project(&id, changes).await.unwrap();
    }

    fn pipeline_and_build(project_id: &ProjectId) -> (Pipeline, Build) {
        let config = PipelineConfig::new(Vec::new(), Vec::new());
        let pipeline = Pipeline::new(project_id.clone(), "ci".to_string(), config);
        let build = Build::new(
            pipeline.id().clone(),
            project_id.clone(),
            1,
            "abc123".to_string(),
            "main".to_string(),
            BuildTrigger::Push,
        );
        (pipeline, build)
    }

    #[tokio::test]
    async fn delete_removes_builds_then_pipelines_then_the_project() {
        let project_id = ProjectId::new();
        let (pipeline, build) = pipeline_and_build(&project_id);
        let mut order = Sequence::new();
        let mut projects = MockProjectRepo::new();
        let mut pipelines = MockPipelineRepo::new();
        let mut builds = MockBuildRepo::new();
        projects.expect_exists().returning(|_| Ok(true));
        builds
            .expect_find_by_project()
            .returning(move |_| Ok(vec![build.clone()]));
        pipelines
            .expect_find_by_project()
            .returning(move |_| Ok(vec![pipeline.clone()]));
        builds
            .expect_delete()
            .times(1)
            .in_sequence(&mut order)
            .returning(|_| Ok(()));
        pipelines
            .expect_delete()
            .times(1)
            .in_sequence(&mut order)
            .returning(|_| Ok(()));
        projects
            .expect_delete()
            .times(1)
            .in_sequence(&mut order)
            .returning(|_| Ok(()));
        let (service, publisher) = service(projects, pipelines, builds);

        service.delete_project(&project_id).await.unwrap();

        assert_eq!(publisher.get_events().await, [] as [DomainEvent; 0]);
    }

    #[tokio::test]
    async fn a_failed_pipeline_deletion_keeps_the_project() {
        let project_id = ProjectId::new();
        let (pipeline, _) = pipeline_and_build(&project_id);
        let mut projects = MockProjectRepo::new();
        projects.expect_exists().returning(|_| Ok(true));
        projects.expect_delete().never();
        let mut pipelines = MockPipelineRepo::new();
        pipelines
            .expect_find_by_project()
            .returning(move |_| Ok(vec![pipeline.clone()]));
        pipelines
            .expect_delete()
            .returning(|_| Err(Error::Repository("down".to_string())));
        let mut builds = MockBuildRepo::new();
        builds
            .expect_find_by_project()
            .returning(|_| Ok(Vec::new()));
        let (service, _) = service(projects, pipelines, builds);

        let result = service.delete_project(&project_id).await;

        assert!(matches!(result, Err(Error::Repository(_))));
    }
}
