//! Application layer - Use cases and application services

pub mod dto;
pub mod local;
pub mod use_cases;

use crate::config::Config;
use crate::domain::events::{EventPublisher, InMemoryEventPublisher};
use crate::domain::repositories::{
    agent::AgentRepository, build::BuildRepository, pipeline::PipelineRepository,
    project::ProjectRepository,
};
use crate::domain::services::{
    agent::AgentService, build::BuildService, pipeline::PipelineService, project::ProjectService,
};
use crate::infrastructure::pipeline_source::TextPipelineParser;
use std::sync::Arc;
use use_cases::{pipeline::PipelineUseCases, project::ProjectUseCases};

/// Application instance
pub struct Application {
    config: Config,
    #[allow(dead_code)]
    event_publisher: Arc<dyn EventPublisher>,
    pipeline_service: Arc<PipelineService>,
    pipeline_use_cases: PipelineUseCases,
    project_use_cases: ProjectUseCases,
    build_service: Arc<BuildService>,
    agent_service: Arc<AgentService>,
}

impl Application {
    /// Create a new application instance
    // Kept `async`: wiring the database pool and repositories (see the TODOs
    // below) needs async I/O, and callers already await this constructor.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn new(config: Config) -> crate::Result<Self> {
        // Validate configuration
        config.validate()?;

        // Create event publisher (in-memory for now)
        let event_publisher = Arc::new(InMemoryEventPublisher::new());

        // TODO: Initialize database connection
        // TODO: Initialize repository implementations

        // For now, we'll return a placeholder
        // This will be properly implemented in the infrastructure layer

        // Shared, so that a project sees its pipelines and builds
        let pipeline_repo = create_placeholder_pipeline_repo();
        let build_repo = create_placeholder_build_repo();

        let pipeline_service = Arc::new(PipelineService::new(
            pipeline_repo.clone(),
            event_publisher.clone(),
        ));
        let project_service = Arc::new(ProjectService::new(
            create_placeholder_project_repo(),
            pipeline_repo,
            build_repo.clone(),
            event_publisher.clone(),
        ));

        Ok(Self {
            config,
            event_publisher: event_publisher.clone(),
            pipeline_use_cases: PipelineUseCases::new(
                pipeline_service.clone(),
                Arc::new(TextPipelineParser),
            ),
            pipeline_service,
            project_use_cases: ProjectUseCases::new(project_service),
            build_service: Arc::new(BuildService::new(build_repo, event_publisher.clone())),
            agent_service: Arc::new(AgentService::new(
                create_placeholder_agent_repo(),
                event_publisher,
            )),
        })
    }

    /// Get the configuration
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Get the pipeline service
    pub fn pipeline_service(&self) -> &PipelineService {
        &self.pipeline_service
    }

    /// Get the pipeline use cases
    pub fn pipeline_use_cases(&self) -> &PipelineUseCases {
        &self.pipeline_use_cases
    }

    /// Get the project use cases
    pub fn project_use_cases(&self) -> &ProjectUseCases {
        &self.project_use_cases
    }

    /// Get the build service
    pub fn build_service(&self) -> &BuildService {
        &self.build_service
    }

    /// Get the agent service
    pub fn agent_service(&self) -> &AgentService {
        &self.agent_service
    }
}

// Placeholder functions - will be replaced with actual implementations
fn create_placeholder_pipeline_repo() -> Arc<dyn PipelineRepository> {
    use crate::infrastructure::repositories::in_memory::InMemoryPipelineRepository;
    Arc::new(InMemoryPipelineRepository::new())
}

fn create_placeholder_project_repo() -> Arc<dyn ProjectRepository> {
    use crate::infrastructure::repositories::in_memory::InMemoryProjectRepository;
    Arc::new(InMemoryProjectRepository::new())
}

fn create_placeholder_build_repo() -> Arc<dyn BuildRepository> {
    use crate::infrastructure::repositories::in_memory::InMemoryBuildRepository;
    Arc::new(InMemoryBuildRepository::new())
}

fn create_placeholder_agent_repo() -> Arc<dyn AgentRepository> {
    use crate::infrastructure::repositories::in_memory::InMemoryAgentRepository;
    Arc::new(InMemoryAgentRepository::new())
}
