//! Pipeline domain service

use crate::domain::entities::pipeline::Pipeline;
use crate::domain::events::EventPublisher;
use crate::domain::repositories::pipeline::PipelineRepository;
use crate::domain::value_objects::{
    pipeline_config::PipelineConfig, pipeline_id::PipelineId, project_id::ProjectId,
};
use std::sync::Arc;

/// Pipeline service
pub struct PipelineService {
    repository: Arc<dyn PipelineRepository>,
    event_publisher: Arc<dyn EventPublisher>,
}

impl PipelineService {
    /// Create a new pipeline service
    pub fn new(
        repository: Arc<dyn PipelineRepository>,
        event_publisher: Arc<dyn EventPublisher>,
    ) -> Self {
        Self {
            repository,
            event_publisher,
        }
    }

    /// Create a new pipeline
    pub async fn create_pipeline(
        &self,
        project_id: ProjectId,
        name: String,
        config: PipelineConfig,
    ) -> crate::Result<Pipeline> {
        self.create_pipeline_with_description(project_id, name, None, config)
            .await
    }

    /// Create a new pipeline with an optional description
    pub async fn create_pipeline_with_description(
        &self,
        project_id: ProjectId,
        name: String,
        description: Option<String>,
        config: PipelineConfig,
    ) -> crate::Result<Pipeline> {
        // Create pipeline
        let mut pipeline = Pipeline::new(project_id, name, config).with_description(description);

        // Validate pipeline, including its configuration
        pipeline.validate()?;

        // Take the events first, so that the stored pipeline does not carry
        // them and a later update does not publish them again
        let events = pipeline.take_events();

        // Save pipeline
        self.repository.save(&pipeline).await?;

        // Publish events
        self.event_publisher.publish_batch(events).await?;

        Ok(pipeline)
    }

    /// Replace a pipeline's name, description and configuration in one save
    ///
    /// The version is incremented, and `PipelineConfigUpdated` published, only
    /// if the configuration differs from the current one.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::NotFound`] if the pipeline does not exist, or
    /// [`crate::Error::Validation`] if the name or configuration is invalid.
    /// Nothing is saved in either case.
    pub async fn update_pipeline(
        &self,
        pipeline_id: &PipelineId,
        name: String,
        description: Option<String>,
        config: PipelineConfig,
    ) -> crate::Result<Pipeline> {
        let mut pipeline = self.get_pipeline(pipeline_id).await?;

        pipeline.update_details(name, description)?;
        if pipeline.config() != &config {
            pipeline.update_config(config)?;
        }

        self.store_update(&mut pipeline).await?;

        Ok(pipeline)
    }

    /// Update pipeline configuration
    pub async fn update_config(
        &self,
        pipeline_id: &PipelineId,
        config: PipelineConfig,
    ) -> crate::Result<()> {
        // Validate configuration
        config.validate()?;

        // Find pipeline
        let mut pipeline = self
            .repository
            .find_by_id(pipeline_id)
            .await?
            .ok_or_else(|| crate::Error::not_found("Pipeline not found"))?;

        // Update configuration
        pipeline.update_config(config)?;

        self.store_update(&mut pipeline).await
    }

    /// Enable a pipeline
    pub async fn enable_pipeline(&self, pipeline_id: &PipelineId) -> crate::Result<()> {
        let mut pipeline = self
            .repository
            .find_by_id(pipeline_id)
            .await?
            .ok_or_else(|| crate::Error::not_found("Pipeline not found"))?;

        pipeline.enable();

        self.store_update(&mut pipeline).await
    }

    /// Disable a pipeline
    pub async fn disable_pipeline(&self, pipeline_id: &PipelineId) -> crate::Result<()> {
        let mut pipeline = self
            .repository
            .find_by_id(pipeline_id)
            .await?
            .ok_or_else(|| crate::Error::not_found("Pipeline not found"))?;

        pipeline.disable();

        self.store_update(&mut pipeline).await
    }

    /// Delete a pipeline
    pub async fn delete_pipeline(&self, pipeline_id: &PipelineId) -> crate::Result<()> {
        // Check if pipeline exists
        if !self.repository.exists(pipeline_id).await? {
            return Err(crate::Error::not_found("Pipeline not found"));
        }

        // Delete pipeline
        self.repository.delete(pipeline_id).await?;

        Ok(())
    }

    /// Get a pipeline by ID
    pub async fn get_pipeline(&self, pipeline_id: &PipelineId) -> crate::Result<Pipeline> {
        self.repository
            .find_by_id(pipeline_id)
            .await?
            .ok_or_else(|| crate::Error::not_found("Pipeline not found"))
    }

    /// Get all pipelines for a project
    pub async fn get_project_pipelines(
        &self,
        project_id: &ProjectId,
    ) -> crate::Result<Vec<Pipeline>> {
        self.repository.find_by_project(project_id).await
    }

    /// Save a changed pipeline, without its pending events, then publish them
    async fn store_update(&self, pipeline: &mut Pipeline) -> crate::Result<()> {
        let events = pipeline.take_events();
        self.repository.update(pipeline).await?;
        self.event_publisher.publish_batch(events).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::events::InMemoryEventPublisher;
    use crate::domain::value_objects::pipeline_config::{Job, Stage, Trigger};
    use mockall::mock;
    use mockall::predicate::*;

    mock! {
        pub PipelineRepo {}

        #[async_trait::async_trait]
        impl PipelineRepository for PipelineRepo {
            async fn save(&self, pipeline: &Pipeline) -> crate::Result<()>;
            async fn find_by_id(&self, id: &PipelineId) -> crate::Result<Option<Pipeline>>;
            async fn find_by_project(&self, project_id: &ProjectId) -> crate::Result<Vec<Pipeline>>;
            async fn find_enabled_by_project(&self, project_id: &ProjectId) -> crate::Result<Vec<Pipeline>>;
            async fn find_all(&self) -> crate::Result<Vec<Pipeline>>;
            async fn update(&self, pipeline: &Pipeline) -> crate::Result<()>;
            async fn delete(&self, id: &PipelineId) -> crate::Result<()>;
            async fn exists(&self, id: &PipelineId) -> crate::Result<bool>;
        }
    }

    fn create_test_config() -> PipelineConfig {
        let mut job = Job::new("test".to_string());
        job.add_command("echo 'test'".to_string());

        PipelineConfig::new(
            vec![Stage::new("build".to_string(), vec![job])],
            vec![Trigger::Manual],
        )
    }

    #[tokio::test]
    async fn test_create_pipeline() {
        let mut mock_repo = MockPipelineRepo::new();
        mock_repo.expect_save().times(1).returning(|_| Ok(()));

        let event_publisher = Arc::new(InMemoryEventPublisher::new());
        let service = PipelineService::new(Arc::new(mock_repo), event_publisher.clone());

        let result = service
            .create_pipeline(
                ProjectId::new(),
                "test-pipeline".to_string(),
                create_test_config(),
            )
            .await;

        assert!(result.is_ok());

        let events = event_publisher.get_events().await;
        assert_eq!(events.len(), 1);
    }

    #[tokio::test]
    async fn test_saved_pipeline_carries_no_pending_events() {
        let mut mock_repo = MockPipelineRepo::new();
        mock_repo
            .expect_save()
            .withf(|pipeline| pipeline.clone().take_events().is_empty())
            .times(1)
            .returning(|_| Ok(()));

        let event_publisher = Arc::new(InMemoryEventPublisher::new());
        let service = PipelineService::new(Arc::new(mock_repo), event_publisher.clone());

        service
            .create_pipeline(ProjectId::new(), "ci".to_string(), create_test_config())
            .await
            .unwrap();

        assert_eq!(event_publisher.get_events().await.len(), 1);
    }

    #[tokio::test]
    async fn test_update_pipeline_bumps_version_only_for_a_new_config() {
        let mut existing = Pipeline::new(ProjectId::new(), "ci".to_string(), create_test_config());
        existing.take_events();
        let id = existing.id().clone();

        let mut mock_repo = MockPipelineRepo::new();
        mock_repo
            .expect_find_by_id()
            .returning(move |_| Ok(Some(existing.clone())));
        mock_repo.expect_update().times(2).returning(|_| Ok(()));

        let event_publisher = Arc::new(InMemoryEventPublisher::new());
        let service = PipelineService::new(Arc::new(mock_repo), event_publisher.clone());

        let renamed = service
            .update_pipeline(&id, "renamed".to_string(), None, create_test_config())
            .await
            .unwrap();
        assert_eq!((renamed.name(), renamed.version()), ("renamed", 1));
        assert!(event_publisher.get_events().await.is_empty());

        let mut config = create_test_config();
        config.add_trigger(Trigger::push(["main"]));
        let reconfigured = service
            .update_pipeline(&id, "ci".to_string(), None, config)
            .await
            .unwrap();
        assert_eq!(reconfigured.version(), 2);
        let events = event_publisher.get_events().await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type(), "pipeline.config_updated");
    }

    #[tokio::test]
    async fn test_failed_update_publishes_nothing() {
        let existing = Pipeline::new(ProjectId::new(), "ci".to_string(), create_test_config());
        let id = existing.id().clone();

        let mut mock_repo = MockPipelineRepo::new();
        mock_repo
            .expect_find_by_id()
            .returning(move |_| Ok(Some(existing.clone())));
        mock_repo
            .expect_update()
            .times(1)
            .returning(|_| Err(crate::Error::repository("disk full")));

        let event_publisher = Arc::new(InMemoryEventPublisher::new());
        let service = PipelineService::new(Arc::new(mock_repo), event_publisher.clone());

        let mut config = create_test_config();
        config.add_trigger(Trigger::push(["main"]));
        let error = service
            .update_pipeline(&id, "ci".to_string(), None, config)
            .await
            .unwrap_err();

        assert!(matches!(error, crate::Error::Repository(_)), "{error:?}");
        assert!(event_publisher.get_events().await.is_empty());
    }
}
