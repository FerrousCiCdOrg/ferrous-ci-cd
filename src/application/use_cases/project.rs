//! Project use cases (spec 03, "Projects"; #52).
//!
//! [`ProjectUseCases`] turns request DTOs into calls of the domain
//! [`ProjectService`] and its results back into DTOs.
//!
//! As in [`super::pipeline`], IDs are taken as strings and a malformed one is a
//! [`crate::Error::Validation`].

use crate::application::dto::pipeline::{PipelineDto, PipelineListDto};
use crate::application::dto::project::{
    CreateProjectRequest, ListProjectsQuery, ProjectDetailsDto, ProjectDto, ProjectListDto,
    UpdateProjectRequest,
};
use crate::domain::entities::project::{Project, ProjectChanges, ProjectVisibility};
use crate::domain::services::project::ProjectService;
use crate::domain::value_objects::project_id::ProjectId;
use crate::{Error, Result};
use std::sync::Arc;

/// Default branch if the client does not say.
const DEFAULT_BRANCH: &str = "main";

/// Projects per page if the client does not say.
const DEFAULT_PAGE_SIZE: u32 = 20;

/// Most projects a client can ask for at once.
const MAX_PAGE_SIZE: u32 = 100;

/// Create, read, update and delete projects.
#[derive(Clone)]
pub struct ProjectUseCases {
    service: Arc<ProjectService>,
}

impl ProjectUseCases {
    /// Use cases over the given domain service.
    pub fn new(service: Arc<ProjectService>) -> Self {
        Self { service }
    }

    /// Create a project.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Validation`] if the name or default branch is blank, the
    /// name starts or ends with whitespace, or the repository URL is not
    /// allowed, [`crate::Error::Conflict`] if the name is taken; nothing is
    /// saved then. Repository and event publisher errors.
    pub async fn create(&self, request: CreateProjectRequest) -> Result<ProjectDto> {
        let default_branch = request
            .default_branch
            .unwrap_or_else(|| DEFAULT_BRANCH.to_string());
        let visibility = request
            .visibility
            .map_or(ProjectVisibility::Private, Into::into);
        let project = Project::new(request.name, request.repository_url, default_branch)
            .with_description(request.description)
            .with_visibility(visibility);

        let project = self.service.create_project(project).await?;
        Ok((&project).into())
    }

    /// Get one project with its settings.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Validation`] if the ID is malformed,
    /// [`crate::Error::NotFound`] if it does not exist. Repository errors.
    pub async fn get(&self, project_id: &str) -> Result<ProjectDetailsDto> {
        let project_id = parse_project_id(project_id)?;
        let project = self.service.get_project(&project_id).await?;
        Ok((&project).into())
    }

    /// Get one project, with its settings, by its exact name.
    ///
    /// # Errors
    ///
    /// [`crate::Error::NotFound`] if no project has the name. Repository
    /// errors.
    pub async fn get_by_name(&self, name: &str) -> Result<ProjectDetailsDto> {
        let project = self.service.get_project_by_name(name).await?;
        Ok((&project).into())
    }

    /// List one page of the projects, oldest first. A page past the end is
    /// empty.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Validation`] if the page is 0 or the limit is not
    /// between 1 and 100. Repository errors.
    pub async fn list(&self, query: ListProjectsQuery) -> Result<ProjectListDto> {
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

        let mut projects = self.service.get_projects().await?;
        // Repositories promise no order.
        projects.sort_by_key(|project| (project.created_at(), *project.id().as_uuid()));
        Ok(ProjectListDto {
            total: projects.len() as u64,
            projects: projects
                .iter()
                .skip((page as usize - 1).saturating_mul(page_size))
                .take(page_size)
                .map(ProjectDto::from)
                .collect(),
            page,
            limit,
        })
    }

    /// Change the given fields of a project; the others keep their values.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Validation`] if the ID is malformed or a new value is
    /// invalid, [`crate::Error::NotFound`] if the project does not exist,
    /// [`crate::Error::Conflict`] if the new name is another project's;
    /// nothing is saved then. Repository errors.
    pub async fn update(
        &self,
        project_id: &str,
        request: UpdateProjectRequest,
    ) -> Result<ProjectDto> {
        let project_id = parse_project_id(project_id)?;
        let changes = ProjectChanges {
            name: request.name,
            description: request.description,
            repository_url: request.repository_url,
            default_branch: request.default_branch,
            visibility: request.visibility.map(Into::into),
        };
        let project = self.service.update_project(&project_id, changes).await?;
        Ok((&project).into())
    }

    /// Delete a project with its pipelines and builds. After a failure, the
    /// project still exists and the deletion can be repeated.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Validation`] if the ID is malformed,
    /// [`crate::Error::NotFound`] if it does not exist. Repository errors.
    pub async fn delete(&self, project_id: &str) -> Result<()> {
        let project_id = parse_project_id(project_id)?;
        self.service.delete_project(&project_id).await
    }

    /// List a project's pipelines, oldest first, as
    /// [`super::pipeline::PipelineUseCases::list`] does.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Validation`] if the ID is malformed,
    /// [`crate::Error::NotFound`] if the project does not exist. Repository
    /// errors.
    pub async fn list_pipelines(&self, project_id: &str) -> Result<PipelineListDto> {
        let project_id = parse_project_id(project_id)?;
        let mut pipelines = self.service.get_project_pipelines(&project_id).await?;
        // Repositories promise no order.
        pipelines.sort_by_key(|pipeline| (pipeline.created_at(), *pipeline.id().as_uuid()));
        Ok(PipelineListDto {
            pipelines: pipelines.iter().map(PipelineDto::from).collect(),
        })
    }
}

fn parse_project_id(id: &str) -> Result<ProjectId> {
    ProjectId::parse(id)
        .map_err(|error| Error::validation(format!("Invalid project ID '{id}': {error}")))
}

#[cfg(test)]
mod tests {
    //! The repositories are mocked here, so that this layer names no
    //! infrastructure; a call that a test does not expect fails it.
    //! `tests/project_use_case_tests.rs` runs the same use cases on the
    //! in-memory repositories.

    use super::*;
    use crate::application::dto::project::ProjectVisibilityDto;
    use crate::domain::entities::pipeline::Pipeline;
    use crate::domain::events::InMemoryEventPublisher;
    use crate::domain::services::project::mocks::{
        MockBuildRepo, MockPipelineRepo, MockProjectRepo,
    };
    use crate::domain::value_objects::pipeline_config::PipelineConfig;

    const URL: &str = "https://example.com/app.git";

    fn project(name: &str) -> Project {
        Project::new(name.to_string(), URL.to_string(), "main".to_string())
    }

    fn use_cases_with(projects: MockProjectRepo, pipelines: MockPipelineRepo) -> ProjectUseCases {
        let mut builds = MockBuildRepo::new();
        builds
            .expect_find_by_project()
            .returning(|_| Ok(Vec::new()));
        ProjectUseCases::new(Arc::new(ProjectService::new(
            Arc::new(projects),
            Arc::new(pipelines),
            Arc::new(builds),
            Arc::new(InMemoryEventPublisher::new()),
        )))
    }

    fn use_cases(projects: MockProjectRepo) -> ProjectUseCases {
        use_cases_with(projects, MockPipelineRepo::new())
    }

    fn create_request(name: &str) -> CreateProjectRequest {
        CreateProjectRequest {
            name: name.to_string(),
            description: None,
            repository_url: URL.to_string(),
            default_branch: None,
            visibility: None,
        }
    }

    #[tokio::test]
    async fn create_fills_in_the_defaults() {
        let mut projects = MockProjectRepo::new();
        projects.expect_find_by_name().returning(|_| Ok(None));
        projects.expect_save().times(1).returning(|_| Ok(()));

        let created = use_cases(projects)
            .create(create_request("app"))
            .await
            .unwrap();

        assert_eq!(created.default_branch, "main");
        assert_eq!(created.visibility, ProjectVisibilityDto::Private);
        assert_eq!(created.created_at, created.updated_at);
    }

    #[tokio::test]
    async fn create_rejects_invalid_values_before_any_repository_call() {
        let invalid = [
            create_request(" "),
            CreateProjectRequest {
                default_branch: Some(" ".to_string()),
                ..create_request("app")
            },
            CreateProjectRequest {
                repository_url: "file:///app".to_string(),
                ..create_request("app")
            },
        ];
        for request in invalid {
            let result = use_cases(MockProjectRepo::new()).create(request).await;
            assert!(matches!(result, Err(Error::Validation(_))), "{result:?}");
        }
    }

    #[tokio::test]
    async fn create_rejects_a_taken_name() {
        let mut projects = MockProjectRepo::new();
        projects
            .expect_find_by_name()
            .returning(|name| Ok(Some(project(name))));

        let result = use_cases(projects).create(create_request("app")).await;

        assert!(matches!(result, Err(Error::Conflict(_))), "{result:?}");
    }

    #[tokio::test]
    async fn get_finds_by_id_and_by_name() {
        let stored = project("app");
        let id = stored.id().to_string();
        let mut projects = MockProjectRepo::new();
        let by_id = stored.clone();
        projects
            .expect_find_by_id()
            .returning(move |_| Ok(Some(by_id.clone())));
        projects
            .expect_find_by_name()
            .returning(move |name| Ok((name == "app").then(|| stored.clone())));
        let use_cases = use_cases(projects);

        let found = use_cases.get(&id).await.unwrap();

        assert_eq!(found.project.id, id);
        assert_eq!(use_cases.get_by_name("app").await.unwrap(), found);
        let missing = use_cases.get_by_name("other").await;
        assert!(matches!(missing, Err(Error::NotFound(_))), "{missing:?}");
    }

    #[tokio::test]
    async fn list_orders_and_pages() {
        let stored: Vec<_> = ["a", "b", "c"].map(project).into();
        let mut projects = MockProjectRepo::new();
        projects
            .expect_find_all()
            .returning(move || Ok(stored.iter().rev().cloned().collect()));
        let use_cases = use_cases(projects);
        let list = |page, limit| use_cases.list(ListProjectsQuery { page, limit });

        let all = list(None, None).await.unwrap();
        assert_eq!((all.total, all.page, all.limit), (3, 1, 20));
        assert!(all
            .projects
            .is_sorted_by_key(|project| (project.created_at, project.id.clone())));

        let second = list(Some(2), Some(2)).await.unwrap();
        assert_eq!(second.total, 3);
        assert_eq!(second.projects, all.projects[2..]);

        let past_the_end = list(Some(u32::MAX), Some(100)).await.unwrap();
        assert_eq!(past_the_end.projects, [] as [ProjectDto; 0]);
    }

    #[tokio::test]
    async fn list_rejects_paging_out_of_range() {
        for (page, limit) in [(Some(0), None), (None, Some(0)), (None, Some(101))] {
            let result = use_cases(MockProjectRepo::new())
                .list(ListProjectsQuery { page, limit })
                .await;
            assert!(matches!(result, Err(Error::Validation(_))), "{result:?}");
        }
    }

    #[tokio::test]
    async fn update_changes_only_the_given_fields() {
        let stored = project("app").with_description(Some("About".to_string()));
        let id = stored.id().to_string();
        let mut projects = MockProjectRepo::new();
        projects
            .expect_find_by_id()
            .returning(move |_| Ok(Some(stored.clone())));
        projects.expect_find_by_name().returning(|_| Ok(None));
        projects
            .expect_update()
            .withf(|project| project.name() == "renamed")
            .times(1)
            .returning(|_| Ok(()));

        let request = UpdateProjectRequest {
            name: Some("renamed".to_string()),
            visibility: Some(ProjectVisibilityDto::Public),
            ..UpdateProjectRequest::default()
        };
        let updated = use_cases(projects).update(&id, request).await.unwrap();

        assert_eq!(updated.name, "renamed");
        assert_eq!(updated.visibility, ProjectVisibilityDto::Public);
        assert_eq!(updated.description.as_deref(), Some("About"));
        assert_eq!(updated.repository_url, URL);
    }

    #[tokio::test]
    async fn delete_removes_the_project() {
        let mut projects = MockProjectRepo::new();
        projects.expect_exists().returning(|_| Ok(true));
        projects.expect_delete().times(1).returning(|_| Ok(()));
        let mut pipelines = MockPipelineRepo::new();
        pipelines
            .expect_find_by_project()
            .returning(|_| Ok(Vec::new()));

        use_cases_with(projects, pipelines)
            .delete(&ProjectId::new().to_string())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn pipelines_are_listed_oldest_first() {
        let project_id = ProjectId::new();
        let stored: Vec<_> = ["first", "second", "third"]
            .map(|name| {
                let config = PipelineConfig::new(Vec::new(), Vec::new());
                Pipeline::new(project_id.clone(), name.to_string(), config)
            })
            .into();
        let mut projects = MockProjectRepo::new();
        projects.expect_exists().returning(|_| Ok(true));
        let mut pipelines = MockPipelineRepo::new();
        pipelines
            .expect_find_by_project()
            .returning(move |_| Ok(stored.iter().rev().cloned().collect()));

        let list = use_cases_with(projects, pipelines)
            .list_pipelines(&project_id.to_string())
            .await
            .unwrap();

        assert_eq!(list.pipelines.len(), 3);
        assert!(list
            .pipelines
            .is_sorted_by_key(|pipeline| (pipeline.created_at, pipeline.id.clone())));
    }

    #[tokio::test]
    async fn a_missing_project_is_not_found() {
        let mut projects = MockProjectRepo::new();
        projects.expect_find_by_id().returning(|_| Ok(None));
        projects.expect_exists().returning(|_| Ok(false));
        let use_cases = use_cases(projects);
        let id = ProjectId::new().to_string();

        assert!(matches!(use_cases.get(&id).await, Err(Error::NotFound(_))));
        let update = use_cases.update(&id, UpdateProjectRequest::default());
        assert!(matches!(update.await, Err(Error::NotFound(_))));
        let delete = use_cases.delete(&id).await;
        assert!(matches!(delete, Err(Error::NotFound(_))));
        let pipelines = use_cases.list_pipelines(&id).await;
        assert!(matches!(pipelines, Err(Error::NotFound(_))));
    }

    #[tokio::test]
    async fn a_malformed_id_is_a_validation_error() {
        let use_cases = use_cases(MockProjectRepo::new());

        let get = use_cases.get("nope").await;
        assert!(matches!(get, Err(Error::Validation(_))));
        let update = use_cases.update("nope", UpdateProjectRequest::default());
        assert!(matches!(update.await, Err(Error::Validation(_))));
        let delete = use_cases.delete("nope").await;
        assert!(matches!(delete, Err(Error::Validation(_))));
        let pipelines = use_cases.list_pipelines("nope").await;
        assert!(matches!(pipelines, Err(Error::Validation(_))));
    }
}
