//! The build use cases over the in-memory repositories: whole lifecycles, the
//! events they publish, and what lists return.

mod common;

use common::TestFixture;
use ferrous_ci_cd::application::dto::build::{
    BuildDetailsDto, BuildStatusDto, ListBuildsQuery, TriggerBuildRequest,
};
use ferrous_ci_cd::application::use_cases::build::BuildUseCases;
use ferrous_ci_cd::domain::build_logs::BuildLogReader;
use ferrous_ci_cd::domain::entities::pipeline::Pipeline;
use ferrous_ci_cd::domain::events::DomainEvent;
use ferrous_ci_cd::domain::repositories::build::{BuildQueryOptions, BuildSortField};
use ferrous_ci_cd::domain::value_objects::{
    agent_id::AgentId, build_id::BuildId, build_status::BuildStatus, project_id::ProjectId,
    user_id::UserId,
};
use ferrous_ci_cd::Error;
use std::collections::HashMap;
use std::sync::Arc;

struct NoLogs;

#[async_trait::async_trait]
impl BuildLogReader for NoLogs {
    async fn read(&self, _build_id: &BuildId) -> ferrous_ci_cd::Result<String> {
        Ok(String::new())
    }
}

/// The use cases with one enabled pipeline and no events published yet.
struct Setup {
    fixture: TestFixture,
    builds: BuildUseCases,
    pipeline: Pipeline,
}

impl Setup {
    async fn new() -> Self {
        let fixture = TestFixture::new().await;
        let builds = BuildUseCases::new(
            fixture.build_service.clone(),
            fixture.pipeline_service.clone(),
            Arc::new(NoLogs),
        );
        let pipeline = add_pipeline(&fixture, ProjectId::new()).await;
        fixture.event_publisher.clear().await;
        Self {
            fixture,
            builds,
            pipeline,
        }
    }

    fn project_id(&self) -> String {
        self.pipeline.project_id().to_string()
    }

    async fn trigger(&self, pipeline: &Pipeline, branch: &str) -> BuildDetailsDto {
        let request = TriggerBuildRequest {
            pipeline_id: pipeline.id().to_string(),
            branch: branch.to_string(),
            commit_sha: "abc123".to_string(),
            parameters: HashMap::from([("VERSION".to_string(), "1.0.0".to_string())]),
        };
        self.builds
            .trigger(
                &pipeline.project_id().to_string(),
                &UserId::new().to_string(),
                request,
            )
            .await
            .unwrap()
    }

    /// Trigger a build and bring it into the given status.
    async fn build_in(&self, status: BuildStatusDto) -> String {
        let id = self.trigger(&self.pipeline, "main").await.build.id;
        match status {
            BuildStatusDto::Pending => {}
            BuildStatusDto::Running => self.apply(&id, "start").await.unwrap(),
            BuildStatusDto::Success => {
                self.apply(&id, "start").await.unwrap();
                self.apply(&id, "succeed").await.unwrap();
            }
            BuildStatusDto::Failed => {
                self.apply(&id, "start").await.unwrap();
                self.apply(&id, "fail").await.unwrap();
            }
            BuildStatusDto::Cancelled => self.apply(&id, "cancel").await.unwrap(),
        }
        id
    }

    async fn apply(&self, id: &str, operation: &str) -> ferrous_ci_cd::Result<()> {
        match operation {
            "start" => self.builds.start(id, &AgentId::new().to_string()).await,
            "succeed" => self.builds.succeed(id).await,
            "fail" => self.builds.fail(id, "tests failed".to_string()).await,
            "cancel" => self.builds.cancel(id).await,
            other => panic!("unknown operation {other}"),
        }
        .map(|_| ())
    }

    async fn event_types(&self) -> Vec<String> {
        let events = self.fixture.event_publisher.get_events().await;
        events.iter().map(|e| e.event_type().to_string()).collect()
    }
}

async fn add_pipeline(fixture: &TestFixture, project_id: ProjectId) -> Pipeline {
    fixture
        .pipeline_service
        .create_pipeline(
            project_id,
            "ci".to_string(),
            TestFixture::create_test_pipeline_config(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn a_successful_build_publishes_each_event_once() {
    let setup = Setup::new().await;
    let agent_id = AgentId::new().to_string();

    let id = setup.trigger(&setup.pipeline, "main").await.build.id;
    let running = setup.builds.start(&id, &agent_id).await.unwrap();
    assert_eq!(running.build.status, BuildStatusDto::Running);
    assert_eq!(running.agent_id, Some(agent_id));
    let done = setup.builds.succeed(&id).await.unwrap();

    assert_eq!(done.build.status, BuildStatusDto::Success);
    assert!(done.duration_seconds.is_some());
    assert_eq!(done.parameters["VERSION"], "1.0.0");
    assert_eq!(setup.builds.get(&id).await.unwrap(), done);
    assert_eq!(
        setup.event_types().await,
        ["build.created", "build.started", "build.completed"]
    );
    assert_completed_as(&setup, BuildStatus::Success).await;
}

#[tokio::test]
async fn a_failed_build_publishes_each_event_once() {
    let setup = Setup::new().await;

    let id = setup.build_in(BuildStatusDto::Failed).await;

    let failed = setup.builds.get(&id).await.unwrap();
    assert_eq!(failed.build.status, BuildStatusDto::Failed);
    assert_eq!(failed.error_message.as_deref(), Some("tests failed"));
    assert_eq!(
        setup.event_types().await,
        ["build.created", "build.started", "build.completed"]
    );
    assert_completed_as(&setup, BuildStatus::Failed).await;
}

async fn assert_completed_as(setup: &Setup, expected: BuildStatus) {
    let events = setup.fixture.event_publisher.get_events().await;
    assert!(
        matches!(
            events.last(),
            Some(DomainEvent::BuildCompleted { status, .. }) if *status == expected
        ),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_cancelled_build_publishes_each_event_once() {
    let setup = Setup::new().await;
    setup.build_in(BuildStatusDto::Cancelled).await;
    assert_eq!(
        setup.event_types().await,
        ["build.created", "build.cancelled"]
    );

    let setup = Setup::new().await;
    let id = setup.build_in(BuildStatusDto::Running).await;
    setup.apply(&id, "cancel").await.unwrap();
    assert_eq!(
        setup.event_types().await,
        ["build.created", "build.started", "build.cancelled"]
    );
}

#[tokio::test]
async fn rejected_transitions_change_nothing_and_publish_nothing() {
    use BuildStatusDto::{Cancelled, Failed, Pending, Running, Success};
    let every_operation = ["start", "succeed", "fail", "cancel"];
    let rejected = [
        (Pending, &["succeed", "fail"][..]),
        (Running, &["start"][..]),
        (Success, &every_operation[..]),
        (Failed, &every_operation[..]),
        (Cancelled, &every_operation[..]),
    ];

    let setup = Setup::new().await;
    for (status, operations) in rejected {
        let id = setup.build_in(status).await;
        let before = setup.builds.get(&id).await.unwrap();
        assert_eq!(before.build.status, status);
        setup.fixture.event_publisher.clear().await;

        for operation in operations {
            let error = setup.apply(&id, operation).await.unwrap_err();
            assert!(
                matches!(error, Error::Conflict(_)),
                "{status:?}, {operation}: {error:?}"
            );
        }

        assert_eq!(setup.builds.get(&id).await.unwrap(), before);
        assert!(setup.event_types().await.is_empty(), "{status:?}");
    }
}

#[tokio::test]
async fn a_rejected_trigger_saves_and_publishes_nothing() {
    let setup = Setup::new().await;
    setup
        .fixture
        .pipeline_service
        .disable_pipeline(setup.pipeline.id())
        .await
        .unwrap();
    setup.fixture.event_publisher.clear().await;

    let error = setup
        .builds
        .trigger(
            &setup.project_id(),
            &UserId::new().to_string(),
            TriggerBuildRequest {
                pipeline_id: setup.pipeline.id().to_string(),
                branch: "main".to_string(),
                commit_sha: "abc123".to_string(),
                parameters: HashMap::new(),
            },
        )
        .await
        .unwrap_err();

    assert!(matches!(error, Error::Conflict(_)), "{error:?}");
    assert!(setup.event_types().await.is_empty());
    let list = setup
        .builds
        .list(&setup.project_id(), ListBuildsQuery::default())
        .await
        .unwrap();
    assert_eq!(list.total, 0);
}

#[tokio::test]
async fn lists_are_filtered() {
    let setup = Setup::new().await;
    let second = add_pipeline(&setup.fixture, setup.pipeline.project_id().clone()).await;
    let foreign = add_pipeline(&setup.fixture, ProjectId::new()).await;
    let on_main = setup.trigger(&setup.pipeline, "main").await.build.id;
    let on_dev = setup.trigger(&setup.pipeline, "dev").await.build.id;
    let of_second = setup.trigger(&second, "main").await.build.id;
    setup.trigger(&foreign, "main").await;
    setup.apply(&on_dev, "cancel").await.unwrap();

    let all = ListBuildsQuery::default;
    let cases = [
        (all(), vec![&on_main, &on_dev, &of_second]),
        (
            ListBuildsQuery {
                branch: Some("main".to_string()),
                ..all()
            },
            vec![&on_main, &of_second],
        ),
        (
            ListBuildsQuery {
                pipeline_id: Some(second.id().to_string()),
                ..all()
            },
            vec![&of_second],
        ),
        (
            ListBuildsQuery {
                status: Some(BuildStatusDto::Cancelled),
                ..all()
            },
            vec![&on_dev],
        ),
        (
            ListBuildsQuery {
                pipeline_id: Some(foreign.id().to_string()),
                ..all()
            },
            vec![],
        ),
    ];

    for (query, mut expected) in cases {
        let list = setup
            .builds
            .list(&setup.project_id(), query.clone())
            .await
            .unwrap();
        let mut found: Vec<_> = list.builds.iter().map(|build| &build.id).collect();
        found.sort();
        expected.sort();
        assert_eq!(found, expected, "{query:?}");
        assert_eq!(list.total, expected.len() as u64, "{query:?}");
    }
}

#[tokio::test]
async fn pages_run_from_newest_to_oldest_without_gaps() {
    let setup = Setup::new().await;
    for _ in 0..5 {
        setup.trigger(&setup.pipeline, "main").await;
        // Creation times must differ for the order to be observable.
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }

    let mut pages = Vec::new();
    for page in 1..=4 {
        let list = setup
            .builds
            .list(
                &setup.project_id(),
                ListBuildsQuery {
                    page: Some(page),
                    limit: Some(2),
                    ..ListBuildsQuery::default()
                },
            )
            .await
            .unwrap();
        assert_eq!((list.total, list.page, list.limit), (5, page, 2));
        pages.push(list.builds.iter().map(|b| b.number).collect::<Vec<_>>());
    }

    assert_eq!(pages, [vec![5, 4], vec![3, 2], vec![1], vec![]]);
}

#[tokio::test]
async fn the_repository_sorts_by_number_in_both_directions() {
    let setup = Setup::new().await;
    for _ in 0..3 {
        setup.trigger(&setup.pipeline, "main").await;
    }

    for (sort_desc, expected) in [(false, [1, 2, 3]), (true, [3, 2, 1])] {
        let options = BuildQueryOptions {
            sort_by: BuildSortField::Number,
            sort_desc,
            ..BuildQueryOptions::default()
        };
        let builds = setup.fixture.build_repo.query(options).await.unwrap();
        let numbers: Vec<_> = builds.iter().map(|build| build.number()).collect();
        assert_eq!(numbers, expected);
    }
}
