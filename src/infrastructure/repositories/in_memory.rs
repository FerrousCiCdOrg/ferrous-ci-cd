//! In-memory repository implementations for testing

use crate::domain::entities::{
    agent::{Agent, AgentStatus},
    build::Build,
    pipeline::Pipeline,
    project::Project,
};
use crate::domain::repositories::{
    agent::AgentRepository,
    build::{BuildQueryOptions, BuildRepository, BuildSortField},
    pipeline::PipelineRepository,
    project::ProjectRepository,
};
use crate::domain::value_objects::{
    agent_id::AgentId, build_id::BuildId, build_status::BuildStatus, pipeline_id::PipelineId,
    project_id::ProjectId,
};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// In-memory pipeline repository
pub struct InMemoryPipelineRepository {
    pipelines: Arc<RwLock<HashMap<String, Pipeline>>>,
}

impl Default for InMemoryPipelineRepository {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryPipelineRepository {
    pub fn new() -> Self {
        Self {
            pipelines: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

#[async_trait]
impl PipelineRepository for InMemoryPipelineRepository {
    async fn save(&self, pipeline: &Pipeline) -> crate::Result<()> {
        let mut pipelines = self.pipelines.write().await;
        pipelines.insert(pipeline.id().to_string(), pipeline.clone());
        Ok(())
    }

    async fn find_by_id(&self, id: &PipelineId) -> crate::Result<Option<Pipeline>> {
        let pipelines = self.pipelines.read().await;
        Ok(pipelines.get(&id.to_string()).cloned())
    }

    async fn find_by_project(&self, project_id: &ProjectId) -> crate::Result<Vec<Pipeline>> {
        let pipelines = self.pipelines.read().await;
        Ok(pipelines
            .values()
            .filter(|p| p.project_id() == project_id)
            .cloned()
            .collect())
    }

    async fn find_enabled_by_project(
        &self,
        project_id: &ProjectId,
    ) -> crate::Result<Vec<Pipeline>> {
        let pipelines = self.pipelines.read().await;
        Ok(pipelines
            .values()
            .filter(|p| p.project_id() == project_id && p.is_enabled())
            .cloned()
            .collect())
    }

    async fn find_all(&self) -> crate::Result<Vec<Pipeline>> {
        let pipelines = self.pipelines.read().await;
        Ok(pipelines.values().cloned().collect())
    }

    async fn update(&self, pipeline: &Pipeline) -> crate::Result<()> {
        self.save(pipeline).await
    }

    async fn delete(&self, id: &PipelineId) -> crate::Result<()> {
        let mut pipelines = self.pipelines.write().await;
        pipelines.remove(&id.to_string());
        Ok(())
    }

    async fn exists(&self, id: &PipelineId) -> crate::Result<bool> {
        let pipelines = self.pipelines.read().await;
        Ok(pipelines.contains_key(&id.to_string()))
    }
}

/// In-memory build repository
pub struct InMemoryBuildRepository {
    builds: Arc<RwLock<HashMap<String, Build>>>,
}

impl Default for InMemoryBuildRepository {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryBuildRepository {
    pub fn new() -> Self {
        Self {
            builds: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

/// Whether a build passes all filters of the options
fn matches_filters(build: &Build, options: &BuildQueryOptions) -> bool {
    fn passes<T: PartialEq + ?Sized>(filter: Option<&T>, value: &T) -> bool {
        filter.is_none_or(|wanted| wanted == value)
    }

    passes(options.project_id.as_ref(), build.project_id())
        && passes(options.pipeline_id.as_ref(), build.pipeline_id())
        && passes(options.status.as_ref(), build.status())
        && passes(options.branch.as_deref(), build.branch())
}

#[async_trait]
impl BuildRepository for InMemoryBuildRepository {
    async fn save(&self, build: &Build) -> crate::Result<()> {
        let mut builds = self.builds.write().await;
        builds.insert(build.id().to_string(), build.clone());
        Ok(())
    }

    async fn find_by_id(&self, id: &BuildId) -> crate::Result<Option<Build>> {
        let builds = self.builds.read().await;
        Ok(builds.get(&id.to_string()).cloned())
    }

    async fn find_by_pipeline(&self, pipeline_id: &PipelineId) -> crate::Result<Vec<Build>> {
        let builds = self.builds.read().await;
        Ok(builds
            .values()
            .filter(|b| b.pipeline_id() == pipeline_id)
            .cloned()
            .collect())
    }

    async fn find_by_project(&self, project_id: &ProjectId) -> crate::Result<Vec<Build>> {
        let builds = self.builds.read().await;
        Ok(builds
            .values()
            .filter(|b| b.project_id() == project_id)
            .cloned()
            .collect())
    }

    async fn query(&self, options: BuildQueryOptions) -> crate::Result<Vec<Build>> {
        let builds = self.builds.read().await;
        let mut matching: Vec<&Build> = builds
            .values()
            .filter(|build| matches_filters(build, &options))
            .collect();

        matching.sort_by(|a, b| {
            let by_field = match options.sort_by {
                BuildSortField::CreatedAt => a.created_at().cmp(&b.created_at()),
                BuildSortField::Number => a.number().cmp(&b.number()),
            };
            let order = by_field.then_with(|| a.id().as_uuid().cmp(b.id().as_uuid()));
            if options.sort_desc {
                order.reverse()
            } else {
                order
            }
        });

        Ok(matching
            .into_iter()
            .skip(options.offset.unwrap_or(0))
            .take(options.limit.unwrap_or(usize::MAX))
            .cloned()
            .collect())
    }

    async fn count(&self, options: &BuildQueryOptions) -> crate::Result<u64> {
        let builds = self.builds.read().await;
        Ok(builds
            .values()
            .filter(|build| matches_filters(build, options))
            .count() as u64)
    }

    async fn find_running(&self) -> crate::Result<Vec<Build>> {
        let builds = self.builds.read().await;
        Ok(builds
            .values()
            .filter(|b| b.status().is_in_progress())
            .cloned()
            .collect())
    }

    async fn next_build_number(&self, pipeline_id: &PipelineId) -> crate::Result<u64> {
        let builds = self.builds.read().await;
        let max_number = builds
            .values()
            .filter(|b| b.pipeline_id() == pipeline_id)
            .map(Build::number)
            .max()
            .unwrap_or(0);
        Ok(max_number + 1)
    }

    async fn update(&self, build: &Build) -> crate::Result<()> {
        self.save(build).await
    }

    async fn delete(&self, id: &BuildId) -> crate::Result<()> {
        let mut builds = self.builds.write().await;
        builds.remove(&id.to_string());
        Ok(())
    }

    async fn count_by_status(&self, status: &BuildStatus) -> crate::Result<u64> {
        let builds = self.builds.read().await;
        Ok(builds.values().filter(|b| b.status() == status).count() as u64)
    }
}

/// In-memory agent repository
pub struct InMemoryAgentRepository {
    agents: Arc<RwLock<HashMap<String, Agent>>>,
}

impl Default for InMemoryAgentRepository {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryAgentRepository {
    pub fn new() -> Self {
        Self {
            agents: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

#[async_trait]
impl AgentRepository for InMemoryAgentRepository {
    async fn save(&self, agent: &Agent) -> crate::Result<()> {
        let mut agents = self.agents.write().await;
        agents.insert(agent.id().to_string(), agent.clone());
        Ok(())
    }

    async fn find_by_id(&self, id: &AgentId) -> crate::Result<Option<Agent>> {
        let agents = self.agents.read().await;
        Ok(agents.get(&id.to_string()).cloned())
    }

    async fn find_by_name(&self, name: &str) -> crate::Result<Option<Agent>> {
        let agents = self.agents.read().await;
        Ok(agents.values().find(|a| a.name() == name).cloned())
    }

    async fn find_all(&self) -> crate::Result<Vec<Agent>> {
        let agents = self.agents.read().await;
        Ok(agents.values().cloned().collect())
    }

    async fn find_by_status(&self, status: &AgentStatus) -> crate::Result<Vec<Agent>> {
        let agents = self.agents.read().await;
        Ok(agents
            .values()
            .filter(|a| a.status() == status)
            .cloned()
            .collect())
    }

    async fn find_available(&self) -> crate::Result<Vec<Agent>> {
        let agents = self.agents.read().await;
        Ok(agents
            .values()
            .filter(|a| a.can_accept_job())
            .cloned()
            .collect())
    }

    async fn find_by_labels(&self, labels: &[(String, String)]) -> crate::Result<Vec<Agent>> {
        let agents = self.agents.read().await;
        Ok(agents
            .values()
            .filter(|a| labels.iter().all(|(key, value)| a.has_label(key, value)))
            .cloned()
            .collect())
    }

    async fn update(&self, agent: &Agent) -> crate::Result<()> {
        self.save(agent).await
    }

    async fn delete(&self, id: &AgentId) -> crate::Result<()> {
        let mut agents = self.agents.write().await;
        agents.remove(&id.to_string());
        Ok(())
    }

    async fn exists(&self, id: &AgentId) -> crate::Result<bool> {
        let agents = self.agents.read().await;
        Ok(agents.contains_key(&id.to_string()))
    }
}

/// In-memory project repository
///
/// Like the database, it refuses to store two projects with the same name.
pub struct InMemoryProjectRepository {
    projects: Arc<RwLock<HashMap<String, Project>>>,
}

impl Default for InMemoryProjectRepository {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryProjectRepository {
    /// Create an empty repository
    pub fn new() -> Self {
        Self {
            projects: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

#[async_trait]
impl ProjectRepository for InMemoryProjectRepository {
    async fn save(&self, project: &Project) -> crate::Result<()> {
        let mut projects = self.projects.write().await;
        if projects
            .values()
            .any(|other| other.name() == project.name() && other.id() != project.id())
        {
            return Err(crate::Error::conflict(format!(
                "Project name '{}' is already taken",
                project.name()
            )));
        }
        projects.insert(project.id().to_string(), project.clone());
        Ok(())
    }

    async fn find_by_id(&self, id: &ProjectId) -> crate::Result<Option<Project>> {
        let projects = self.projects.read().await;
        Ok(projects.get(&id.to_string()).cloned())
    }

    async fn find_by_name(&self, name: &str) -> crate::Result<Option<Project>> {
        let projects = self.projects.read().await;
        Ok(projects.values().find(|p| p.name() == name).cloned())
    }

    async fn find_all(&self) -> crate::Result<Vec<Project>> {
        let projects = self.projects.read().await;
        Ok(projects.values().cloned().collect())
    }

    async fn update(&self, project: &Project) -> crate::Result<()> {
        self.save(project).await
    }

    async fn delete(&self, id: &ProjectId) -> crate::Result<()> {
        let mut projects = self.projects.write().await;
        projects.remove(&id.to_string());
        Ok(())
    }

    async fn exists(&self, id: &ProjectId) -> crate::Result<bool> {
        let projects = self.projects.read().await;
        Ok(projects.contains_key(&id.to_string()))
    }

    async fn name_exists(&self, name: &str) -> crate::Result<bool> {
        let projects = self.projects.read().await;
        Ok(projects.values().any(|p| p.name() == name))
    }
}
