//! Pipeline use cases (spec 03, "Pipelines"; #50).
//!
//! [`PipelineUseCases`] turns request DTOs into calls of the domain
//! [`PipelineService`] and its results back into DTOs. Definitions are parsed
//! through the [`PipelineDefinitionParser`] port, so an invalid one is rejected
//! with [`crate::Error::Validation`] before the repository is touched.
//!
//! IDs are taken as strings, as the DTOs return them, so that callers need no
//! domain types; a malformed one is a [`crate::Error::Validation`] too.

use crate::application::dto::pipeline::{
    CreatePipelineRequest, PipelineDefinitionDto, PipelineDetailsDto, PipelineDto, PipelineListDto,
    UpdatePipelineRequest,
};
use crate::domain::pipeline_definition::{PipelineDefinitionParser, PipelineFormat};
use crate::domain::services::pipeline::PipelineService;
use crate::domain::value_objects::{
    pipeline_config::PipelineConfig, pipeline_id::PipelineId, project_id::ProjectId,
};
use crate::{Error, Result};
use std::sync::Arc;

/// Create, read, update and delete pipelines.
#[derive(Clone)]
pub struct PipelineUseCases {
    service: Arc<PipelineService>,
    parser: Arc<dyn PipelineDefinitionParser>,
}

impl PipelineUseCases {
    /// Use cases over the given domain service and definition parser.
    pub fn new(service: Arc<PipelineService>, parser: Arc<dyn PipelineDefinitionParser>) -> Self {
        Self { service, parser }
    }

    /// Create a pipeline in a project.
    ///
    /// The project's existence is not checked here.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Validation`] if the project ID, the definition or the
    /// name is invalid; nothing is saved then. Repository and event publisher errors.
    pub async fn create(
        &self,
        project_id: &str,
        request: CreatePipelineRequest,
    ) -> Result<PipelineDetailsDto> {
        let project_id = parse_project_id(project_id)?;
        let config = self.parse(&request.config)?;
        let pipeline = self
            .service
            .create_pipeline_with_description(project_id, request.name, request.description, config)
            .await?;
        Ok((&pipeline).into())
    }

    /// Get one pipeline with its configuration.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Validation`] if the ID is malformed,
    /// [`crate::Error::NotFound`] if it does not exist. Repository errors.
    pub async fn get(&self, pipeline_id: &str) -> Result<PipelineDetailsDto> {
        let pipeline_id = parse_pipeline_id(pipeline_id)?;
        let pipeline = self.service.get_pipeline(&pipeline_id).await?;
        Ok((&pipeline).into())
    }

    /// List a project's pipelines, oldest first. A project without pipelines,
    /// or an unknown one, gives an empty list.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Validation`] if the ID is malformed. Repository errors.
    pub async fn list(&self, project_id: &str) -> Result<PipelineListDto> {
        let project_id = parse_project_id(project_id)?;
        let mut pipelines = self.service.get_project_pipelines(&project_id).await?;
        // Repositories promise no order.
        pipelines.sort_by_key(|pipeline| (pipeline.created_at(), *pipeline.id().as_uuid()));
        Ok(PipelineListDto {
            pipelines: pipelines.iter().map(PipelineDto::from).collect(),
        })
    }

    /// Replace a pipeline's name, description and configuration.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Validation`] if the ID, the definition or the name is
    /// invalid,
    /// [`crate::Error::NotFound`] if the pipeline does not exist; nothing is
    /// saved then. Repository and event publisher errors.
    pub async fn update(
        &self,
        pipeline_id: &str,
        request: UpdatePipelineRequest,
    ) -> Result<PipelineDetailsDto> {
        let pipeline_id = parse_pipeline_id(pipeline_id)?;
        let config = self.parse(&request.config)?;
        let pipeline = self
            .service
            .update_pipeline(&pipeline_id, request.name, request.description, config)
            .await?;
        Ok((&pipeline).into())
    }

    /// Delete a pipeline.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Validation`] if the ID is malformed,
    /// [`crate::Error::NotFound`] if it does not exist. Repository errors.
    pub async fn delete(&self, pipeline_id: &str) -> Result<()> {
        let pipeline_id = parse_pipeline_id(pipeline_id)?;
        self.service.delete_pipeline(&pipeline_id).await
    }

    fn parse(&self, definition: &PipelineDefinitionDto) -> Result<PipelineConfig> {
        match definition {
            PipelineDefinitionDto::Text { format, text } => self.parser.parse(text, *format),
            // Neither key exists in a configuration: this was meant as text.
            PipelineDefinitionDto::Inline(value)
                if value.get("format").is_some() || value.get("text").is_some() =>
            {
                Err(Error::validation(
                    "A definition given as text takes exactly two fields: \
                     `format` (yaml, toml or json) and `text` (a string)",
                ))
            }
            PipelineDefinitionDto::Inline(value) => {
                self.parser.parse(&value.to_string(), PipelineFormat::Json)
            }
        }
    }
}

fn parse_pipeline_id(id: &str) -> Result<PipelineId> {
    PipelineId::parse(id)
        .map_err(|error| Error::validation(format!("Invalid pipeline ID '{id}': {error}")))
}

fn parse_project_id(id: &str) -> Result<ProjectId> {
    ProjectId::parse(id)
        .map_err(|error| Error::validation(format!("Invalid project ID '{id}': {error}")))
}

#[cfg(test)]
mod tests {
    //! The parser and the repository are mocked here, so that this layer names
    //! no infrastructure. `tests/pipeline_use_case_tests.rs` runs the same use
    //! cases on real YAML and TOML.

    use super::*;
    use crate::domain::entities::pipeline::Pipeline;
    use crate::domain::events::InMemoryEventPublisher;
    use crate::domain::repositories::pipeline::PipelineRepository;
    use crate::domain::value_objects::pipeline_config::{Job, Stage, Trigger};
    use mockall::mock;

    mock! {
        Repo {}

        #[async_trait::async_trait]
        impl PipelineRepository for Repo {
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
        Parser {}

        impl PipelineDefinitionParser for Parser {
            fn parse(&self, text: &str, format: PipelineFormat) -> Result<PipelineConfig>;
        }
    }

    fn config(command: &str) -> PipelineConfig {
        let mut job = Job::new("compile".to_string());
        job.add_command(command.to_string());
        PipelineConfig::new(
            vec![Stage::new("build".to_string(), vec![job])],
            vec![Trigger::Manual],
        )
    }

    fn pipeline(name: &str) -> Pipeline {
        Pipeline::new(ProjectId::new(), name.to_string(), config("old"))
    }

    fn use_cases(repo: MockRepo, parser: MockParser) -> PipelineUseCases {
        let publisher = Arc::new(InMemoryEventPublisher::new());
        let service = PipelineService::new(Arc::new(repo), publisher);
        PipelineUseCases::new(Arc::new(service), Arc::new(parser))
    }

    fn parser_returning(config: PipelineConfig) -> MockParser {
        let mut parser = MockParser::new();
        parser
            .expect_parse()
            .withf(|text, format| text == "definition" && *format == PipelineFormat::Toml)
            .times(1)
            .return_once(move |_, _| Ok(config));
        parser
    }

    fn definition() -> PipelineDefinitionDto {
        PipelineDefinitionDto::Text {
            format: PipelineFormat::Toml,
            text: "definition".to_string(),
        }
    }

    fn create_request(name: &str) -> CreatePipelineRequest {
        CreatePipelineRequest {
            name: name.to_string(),
            description: Some("About".to_string()),
            config: definition(),
        }
    }

    fn update_request(name: &str) -> UpdatePipelineRequest {
        UpdatePipelineRequest {
            name: name.to_string(),
            description: None,
            config: definition(),
        }
    }

    // A mock without expectations panics when called, so the tests below that
    // set none for `save` / `update` also show that nothing is saved.

    #[tokio::test]
    async fn create_saves_and_returns_the_pipeline() {
        let mut repo = MockRepo::new();
        repo.expect_save()
            .withf(|saved| saved.name() == "ci" && saved.description() == Some("About"))
            .times(1)
            .returning(|_| Ok(()));
        let project_id = ProjectId::new();

        let created = use_cases(repo, parser_returning(config("new")))
            .create(&project_id.to_string(), create_request("ci"))
            .await
            .unwrap();

        assert_eq!(created.pipeline.project_id, project_id.to_string());
        assert_eq!(created.pipeline.name, "ci");
        assert_eq!(created.pipeline.description.as_deref(), Some("About"));
        assert!(created.pipeline.enabled);
        assert_eq!(created.pipeline.version, 1);
        assert_eq!(created.config, config("new"));
    }

    #[tokio::test]
    async fn rejected_definitions_are_never_saved() {
        let rejecting = || {
            let mut parser = MockParser::new();
            parser
                .expect_parse()
                .returning(|_, _| Err(Error::validation("bad syntax")));
            parser
        };

        let error = use_cases(MockRepo::new(), rejecting())
            .create(&ProjectId::new().to_string(), create_request("ci"))
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Validation(_)), "{error:?}");

        let error = use_cases(MockRepo::new(), rejecting())
            .update(&PipelineId::new().to_string(), update_request("ci"))
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Validation(_)), "{error:?}");
    }

    #[tokio::test]
    async fn structural_faults_are_rejected_by_the_domain_too() {
        let no_stages = PipelineConfig::new(vec![], vec![Trigger::Manual]);
        let empty_stage = PipelineConfig::new(
            vec![Stage::new("build".to_string(), vec![])],
            vec![Trigger::Manual],
        );

        for invalid in [no_stages, empty_stage] {
            let error = use_cases(MockRepo::new(), parser_returning(invalid.clone()))
                .create(&ProjectId::new().to_string(), create_request("ci"))
                .await
                .unwrap_err();
            assert!(matches!(error, Error::Validation(_)), "{error:?}");

            let mut repo = MockRepo::new();
            repo.expect_find_by_id()
                .returning(|_| Ok(Some(pipeline("ci"))));
            let error = use_cases(repo, parser_returning(invalid))
                .update(&PipelineId::new().to_string(), update_request("ci"))
                .await
                .unwrap_err();
            assert!(matches!(error, Error::Validation(_)), "{error:?}");
        }
    }

    #[tokio::test]
    async fn an_invalid_name_is_never_saved() {
        let error = use_cases(MockRepo::new(), parser_returning(config("new")))
            .create(&ProjectId::new().to_string(), create_request(""))
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Validation(_)), "{error:?}");

        let mut repo = MockRepo::new();
        repo.expect_find_by_id()
            .returning(|_| Ok(Some(pipeline("ci"))));
        let error = use_cases(repo, parser_returning(config("new")))
            .update(&PipelineId::new().to_string(), update_request(""))
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Validation(_)), "{error:?}");
    }

    #[tokio::test]
    async fn get_returns_the_pipeline_with_its_config() {
        let stored = pipeline("ci");
        let id = stored.id().clone();
        let mut repo = MockRepo::new();
        repo.expect_find_by_id()
            .returning(move |_| Ok(Some(stored.clone())));

        let found = use_cases(repo, MockParser::new())
            .get(&id.to_string())
            .await
            .unwrap();

        assert_eq!(found.pipeline.id, id.to_string());
        assert_eq!(found.config, config("old"));
    }

    #[tokio::test]
    async fn list_returns_the_projects_pipelines_oldest_first() {
        let first = pipeline("first");
        // Creation times must differ for the order to be observable.
        std::thread::sleep(std::time::Duration::from_millis(2));
        let second = pipeline("second");
        let mut repo = MockRepo::new();
        repo.expect_find_by_project()
            .returning(move |_| Ok(vec![second.clone(), first.clone()]));

        let list = use_cases(repo, MockParser::new())
            .list(&ProjectId::new().to_string())
            .await
            .unwrap();

        let names: Vec<_> = list.pipelines.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["first", "second"]);
    }

    #[tokio::test]
    async fn update_replaces_name_description_and_config() {
        let stored = pipeline("ci").with_description(Some("Old".to_string()));
        let id = stored.id().clone();
        let mut repo = MockRepo::new();
        repo.expect_find_by_id()
            .returning(move |_| Ok(Some(stored.clone())));
        repo.expect_update()
            .withf(|saved| saved.name() == "renamed" && saved.config() == &config("new"))
            .times(1)
            .returning(|_| Ok(()));

        let updated = use_cases(repo, parser_returning(config("new")))
            .update(&id.to_string(), update_request("renamed"))
            .await
            .unwrap();

        assert_eq!(updated.pipeline.id, id.to_string());
        assert_eq!(updated.pipeline.name, "renamed");
        assert_eq!(updated.pipeline.description, None);
        assert_eq!(updated.pipeline.version, 2);
        assert_eq!(updated.config, config("new"));
    }

    #[tokio::test]
    async fn delete_removes_the_pipeline() {
        let id = PipelineId::new();
        let expected = id.clone();
        let mut repo = MockRepo::new();
        repo.expect_exists().returning(|_| Ok(true));
        repo.expect_delete()
            .withf(move |deleted| deleted == &expected)
            .times(1)
            .returning(|_| Ok(()));

        use_cases(repo, MockParser::new())
            .delete(&id.to_string())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn get_update_and_delete_report_a_missing_pipeline() {
        let missing = || {
            let mut repo = MockRepo::new();
            repo.expect_find_by_id().returning(|_| Ok(None));
            repo.expect_exists().returning(|_| Ok(false));
            repo
        };
        let id = PipelineId::new();

        let error = use_cases(missing(), MockParser::new())
            .get(&id.to_string())
            .await
            .unwrap_err();
        assert!(matches!(error, Error::NotFound(_)), "{error:?}");

        let error = use_cases(missing(), parser_returning(config("new")))
            .update(&id.to_string(), update_request("ci"))
            .await
            .unwrap_err();
        assert!(matches!(error, Error::NotFound(_)), "{error:?}");

        let error = use_cases(missing(), MockParser::new())
            .delete(&id.to_string())
            .await
            .unwrap_err();
        assert!(matches!(error, Error::NotFound(_)), "{error:?}");
    }

    #[tokio::test]
    async fn malformed_ids_are_validation_errors() {
        let use_cases = use_cases(MockRepo::new(), MockParser::new());
        let id = "not-a-uuid";

        let errors = [
            use_cases.create(id, create_request("ci")).await.err(),
            use_cases.get(id).await.err(),
            use_cases.list(id).await.err(),
            use_cases.update(id, update_request("ci")).await.err(),
            use_cases.delete(id).await.err(),
        ];

        for error in errors {
            assert!(matches!(error, Some(Error::Validation(_))), "{error:?}");
        }
    }

    #[tokio::test]
    async fn repository_failures_are_passed_on() {
        let mut repo = MockRepo::new();
        repo.expect_save()
            .returning(|_| Err(Error::repository("disk full")));

        let error = use_cases(repo, parser_returning(config("new")))
            .create(&ProjectId::new().to_string(), create_request("ci"))
            .await
            .unwrap_err();

        assert!(matches!(error, Error::Repository(_)), "{error:?}");
    }
}
