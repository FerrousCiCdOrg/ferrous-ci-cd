//! The project use cases over the in-memory repositories, shared with the
//! pipeline and build services.

mod common;

use common::TestFixture;
use ferrous_ci_cd::application::dto::pipeline::PipelineDto;
use ferrous_ci_cd::application::dto::project::{
    CreateProjectRequest, ListProjectsQuery, ProjectDto, UpdateProjectRequest,
};
use ferrous_ci_cd::application::use_cases::{pipeline::PipelineUseCases, project::ProjectUseCases};
use ferrous_ci_cd::application::Application;
use ferrous_ci_cd::domain::entities::build::BuildTrigger;
use ferrous_ci_cd::domain::entities::pipeline::Pipeline;
use ferrous_ci_cd::domain::events::DomainEvent;
use ferrous_ci_cd::domain::repositories::project::ProjectRepository;
use ferrous_ci_cd::domain::services::project::ProjectService;
use ferrous_ci_cd::domain::value_objects::project_id::ProjectId;
use ferrous_ci_cd::infrastructure::pipeline_source::TextPipelineParser;
use ferrous_ci_cd::infrastructure::repositories::in_memory::InMemoryProjectRepository;
use ferrous_ci_cd::{Config, Error};
use std::sync::Arc;

fn use_cases(fixture: &TestFixture) -> ProjectUseCases {
    ProjectUseCases::new(Arc::new(ProjectService::new(
        Arc::new(InMemoryProjectRepository::new()),
        fixture.pipeline_repo.clone(),
        fixture.build_repo.clone(),
        fixture.event_publisher.clone(),
    )))
}

fn request(name: &str) -> CreateProjectRequest {
    CreateProjectRequest {
        name: name.to_string(),
        description: Some("About".to_string()),
        repository_url: format!("https://example.com/{name}.git"),
        default_branch: None,
        visibility: None,
    }
}

fn rename(name: &str) -> UpdateProjectRequest {
    UpdateProjectRequest {
        name: Some(name.to_string()),
        ..UpdateProjectRequest::default()
    }
}

async fn all(use_cases: &ProjectUseCases) -> Vec<ProjectDto> {
    use_cases
        .list(ListProjectsQuery::default())
        .await
        .unwrap()
        .projects
}

/// Add a pipeline with one build to a project.
async fn add_pipeline(fixture: &TestFixture, project_id: &str, name: &str) -> Pipeline {
    let project_id = ProjectId::parse(project_id).unwrap();
    let pipeline = fixture
        .pipeline_service
        .create_pipeline(
            project_id.clone(),
            name.to_string(),
            TestFixture::create_test_pipeline_config(),
        )
        .await
        .unwrap();
    fixture
        .build_service
        .create_build(
            pipeline.id().clone(),
            project_id,
            "abc123".to_string(),
            "main".to_string(),
            BuildTrigger::Push,
        )
        .await
        .unwrap();
    pipeline
}

#[tokio::test]
async fn a_project_goes_through_its_whole_life() {
    let fixture = TestFixture::new().await;
    let use_cases = use_cases(&fixture);

    let created = use_cases.create(request("app")).await.unwrap();
    let events = fixture.event_publisher.get_events().await;
    assert!(
        matches!(&events[..], [DomainEvent::ProjectCreated { project_id, .. }]
            if project_id.to_string() == created.id),
        "{events:?}"
    );
    assert_eq!(use_cases.get(&created.id).await.unwrap().project, created);
    assert_eq!(all(&use_cases).await, std::slice::from_ref(&created));

    let updated = use_cases
        .update(
            &created.id,
            UpdateProjectRequest {
                description: Some(None),
                repository_url: Some("git@example.com:team/app.git".to_string()),
                ..rename("renamed")
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.description, None);
    assert_eq!(updated.repository_url, "git@example.com:team/app.git");
    assert_eq!(updated.default_branch, "main");
    assert_eq!(updated.created_at, created.created_at);
    let by_name = use_cases.get_by_name("renamed").await.unwrap();
    assert_eq!(by_name.project, updated);
    let old_name = use_cases.get_by_name("app").await;
    assert!(matches!(old_name, Err(Error::NotFound(_))));

    use_cases.delete(&created.id).await.unwrap();
    assert_eq!(all(&use_cases).await, [] as [ProjectDto; 0]);
    let again = use_cases.delete(&created.id).await;
    assert!(matches!(again, Err(Error::NotFound(_))));
    // Only the creation is an event.
    assert_eq!(fixture.event_publisher.get_events().await.len(), 1);
}

#[tokio::test]
async fn a_rejected_creation_saves_and_publishes_nothing() {
    let fixture = TestFixture::new().await;
    let use_cases = use_cases(&fixture);
    let with_token = CreateProjectRequest {
        repository_url: "https://user:s3cret@example.com/app.git".to_string(),
        ..request("app")
    };
    let blank_branch = CreateProjectRequest {
        default_branch: Some(String::new()),
        ..request("app")
    };

    for request in [request("\t"), request(" app"), with_token, blank_branch] {
        let error = use_cases.create(request).await.unwrap_err();
        assert!(matches!(error, Error::Validation(_)), "{error}");
        assert!(!format!("{error:?}").contains("s3cret"));
    }

    assert_eq!(all(&use_cases).await, [] as [ProjectDto; 0]);
    assert_eq!(
        fixture.event_publisher.get_events().await,
        [] as [DomainEvent; 0]
    );
}

#[tokio::test]
async fn names_are_unique() {
    let fixture = TestFixture::new().await;
    let use_cases = use_cases(&fixture);
    let first = use_cases.create(request("first")).await.unwrap();
    let second = use_cases.create(request("second")).await.unwrap();

    let duplicate = use_cases.create(request("first")).await;
    assert!(matches!(duplicate, Err(Error::Conflict(_))));
    let taken = use_cases.update(&second.id, rename("first")).await;
    assert!(matches!(taken, Err(Error::Conflict(_))));

    assert_eq!(use_cases.get(&second.id).await.unwrap().project, second);
    assert_eq!(all(&use_cases).await.len(), 2);
    assert_eq!(fixture.event_publisher.get_events().await.len(), 2);

    // Its own name is not taken, and changes nothing.
    let same = use_cases.update(&first.id, rename("first")).await.unwrap();
    assert_eq!(same, first);
}

#[tokio::test]
async fn an_update_with_one_invalid_value_changes_nothing() {
    let fixture = TestFixture::new().await;
    let use_cases = use_cases(&fixture);
    let created = use_cases.create(request("app")).await.unwrap();

    let invalid = [
        rename(" "),
        rename("renamed "),
        UpdateProjectRequest {
            default_branch: Some(" ".to_string()),
            ..rename("renamed")
        },
        UpdateProjectRequest {
            repository_url: Some("ext::sh".to_string()),
            ..rename("renamed")
        },
    ];
    for request in invalid {
        let result = use_cases.update(&created.id, request).await;
        assert!(matches!(result, Err(Error::Validation(_))), "{result:?}");
    }

    assert_eq!(use_cases.get(&created.id).await.unwrap().project, created);
}

#[tokio::test]
async fn pages_cover_every_project_once_and_in_order() {
    let fixture = TestFixture::new().await;
    let use_cases = use_cases(&fixture);
    for name in ["a", "b", "c", "d", "e"] {
        use_cases.create(request(name)).await.unwrap();
    }

    let mut paged = Vec::new();
    for page in 1..=3 {
        let query = ListProjectsQuery {
            page: Some(page),
            limit: Some(2),
        };
        let list = use_cases.list(query).await.unwrap();
        assert_eq!((list.total, list.page, list.limit), (5, page, 2));
        paged.extend(list.projects);
    }

    assert_eq!(paged.len(), 5);
    assert_eq!(paged, all(&use_cases).await);
}

#[tokio::test]
async fn pipelines_are_listed_as_the_pipeline_use_cases_do() {
    let fixture = TestFixture::new().await;
    let use_cases = use_cases(&fixture);
    let project = use_cases.create(request("app")).await.unwrap();
    let empty = use_cases.list_pipelines(&project.id).await.unwrap();
    assert_eq!(empty.pipelines, [] as [PipelineDto; 0]);

    for name in ["lint", "test", "deploy"] {
        add_pipeline(&fixture, &project.id, name).await;
    }

    let listed = use_cases.list_pipelines(&project.id).await.unwrap();
    assert_eq!(listed.pipelines.len(), 3);
    let pipeline_use_cases = PipelineUseCases::new(
        fixture.pipeline_service.clone(),
        Arc::new(TextPipelineParser),
    );
    assert_eq!(listed, pipeline_use_cases.list(&project.id).await.unwrap());

    let unknown = use_cases
        .list_pipelines(&ProjectId::new().to_string())
        .await;
    assert!(matches!(unknown, Err(Error::NotFound(_))));
}

#[tokio::test]
async fn deleting_a_project_takes_only_its_own_pipelines_and_builds() {
    let fixture = TestFixture::new().await;
    let use_cases = use_cases(&fixture);
    let doomed = use_cases.create(request("doomed")).await.unwrap();
    let kept = use_cases.create(request("kept")).await.unwrap();
    for name in ["ci", "deploy"] {
        add_pipeline(&fixture, &doomed.id, name).await;
    }
    let kept_pipeline = add_pipeline(&fixture, &kept.id, "ci").await;

    use_cases.delete(&doomed.id).await.unwrap();

    let doomed_id = ProjectId::parse(&doomed.id).unwrap();
    let pipelines = fixture.pipeline_repo.find_all().await.unwrap();
    assert_eq!(pipelines.len(), 1);
    assert_eq!(pipelines[0].id(), kept_pipeline.id());
    let builds = fixture.build_repo.find_by_project(&doomed_id).await;
    assert!(builds.unwrap().is_empty());
    let kept_builds = fixture.build_repo.find_by_pipeline(kept_pipeline.id());
    assert_eq!(kept_builds.await.unwrap().len(), 1);
    assert_eq!(all(&use_cases).await, [kept]);
}

#[tokio::test]
async fn the_in_memory_repository_itself_refuses_a_second_project_of_a_name() {
    let repository = InMemoryProjectRepository::new();
    let project = TestFixture::create_test_project();
    repository.save(&project).await.unwrap();
    repository.save(&project).await.unwrap();

    let result = repository.save(&TestFixture::create_test_project()).await;

    assert!(matches!(result, Err(Error::Conflict(_))));
    assert_eq!(repository.find_all().await.unwrap().len(), 1);
    assert!(repository.name_exists(project.name()).await.unwrap());
}

#[tokio::test]
async fn the_application_shares_its_repositories_with_the_project_use_cases() {
    let app = Application::new(Config::default()).await.unwrap();
    let use_cases = app.project_use_cases();
    let project = use_cases.create(request("app")).await.unwrap();
    let project_id = ProjectId::parse(&project.id).unwrap();
    let pipeline = app
        .pipeline_service()
        .create_pipeline(
            project_id.clone(),
            "ci".to_string(),
            TestFixture::create_test_pipeline_config(),
        )
        .await
        .unwrap();
    let build = app
        .build_service()
        .create_build(
            pipeline.id().clone(),
            project_id,
            "abc123".to_string(),
            "main".to_string(),
            BuildTrigger::Push,
        )
        .await
        .unwrap();

    let listed = use_cases.list_pipelines(&project.id).await.unwrap();
    assert_eq!(listed.pipelines[0].id, pipeline.id().to_string());

    use_cases.delete(&project.id).await.unwrap();
    let pipeline = app.pipeline_service().get_pipeline(pipeline.id()).await;
    assert!(matches!(pipeline, Err(Error::NotFound(_))));
    let build = app.build_service().get_build(build.id()).await;
    assert!(matches!(build, Err(Error::NotFound(_))));
}
