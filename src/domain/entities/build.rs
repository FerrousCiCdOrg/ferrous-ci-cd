//! Build entity - Represents a pipeline execution instance

use crate::domain::events::DomainEvent;
use crate::domain::value_objects::{
    agent_id::AgentId, build_id::BuildId, build_status::BuildStatus, pipeline_id::PipelineId,
    project_id::ProjectId,
};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;

/// Build entity representing an execution of a pipeline
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Build {
    /// Unique identifier for the build
    id: BuildId,

    /// Pipeline this build belongs to
    pipeline_id: PipelineId,

    /// Project this build belongs to
    project_id: ProjectId,

    /// Build number (sequential per pipeline)
    number: u64,

    /// Current status of the build
    status: BuildStatus,

    /// Git commit SHA
    commit_sha: String,

    /// Git branch
    branch: String,

    /// Commit message
    commit_message: Option<String>,

    /// Commit author
    commit_author: Option<String>,

    /// Agent executing the build
    agent_id: Option<AgentId>,

    /// Build parameters
    parameters: HashMap<String, String>,

    /// Environment variables
    environment: HashMap<String, String>,

    /// Build start time
    started_at: Option<DateTime<Utc>>,

    /// Build completion time
    completed_at: Option<DateTime<Utc>>,

    /// Build trigger type
    trigger: BuildTrigger,

    /// Build logs URL
    logs_url: Option<String>,

    /// Artifacts produced by this build
    artifacts: Vec<String>,

    /// Error message if build failed
    error_message: Option<String>,

    /// Creation timestamp
    created_at: DateTime<Utc>,

    /// Last update timestamp
    updated_at: DateTime<Utc>,

    /// Domain events
    events: Vec<DomainEvent>,
}

/// Build trigger types
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type")]
pub enum BuildTrigger {
    /// Manual trigger by a user
    Manual { user_id: String },
    /// Git push trigger
    Push,
    /// Pull request trigger
    PullRequest { pr_number: u32 },
    /// Scheduled trigger
    Schedule { cron: String },
    /// API trigger
    Api { token: String },
    /// Webhook trigger
    Webhook { source: String },
}

/// Written by hand to keep the token of [`BuildTrigger::Api`] out of logs and
/// error messages.
impl fmt::Debug for BuildTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Manual { user_id } => f.debug_struct("Manual").field("user_id", user_id).finish(),
            Self::Push => f.write_str("Push"),
            Self::PullRequest { pr_number } => f
                .debug_struct("PullRequest")
                .field("pr_number", pr_number)
                .finish(),
            Self::Schedule { cron } => f.debug_struct("Schedule").field("cron", cron).finish(),
            Self::Api { token: _ } => f.debug_struct("Api").field("token", &"[redacted]").finish(),
            Self::Webhook { source } => f.debug_struct("Webhook").field("source", source).finish(),
        }
    }
}

impl Build {
    /// Create a new build
    pub fn new(
        pipeline_id: PipelineId,
        project_id: ProjectId,
        number: u64,
        commit_sha: String,
        branch: String,
        trigger: BuildTrigger,
    ) -> Self {
        let now = Utc::now();
        let id = BuildId::new();

        let mut build = Self {
            id: id.clone(),
            pipeline_id: pipeline_id.clone(),
            project_id: project_id.clone(),
            number,
            status: BuildStatus::Pending,
            commit_sha,
            branch,
            commit_message: None,
            commit_author: None,
            agent_id: None,
            parameters: HashMap::new(),
            environment: HashMap::new(),
            started_at: None,
            completed_at: None,
            trigger,
            logs_url: None,
            artifacts: Vec::new(),
            error_message: None,
            created_at: now,
            updated_at: now,
            events: Vec::new(),
        };

        build.events.push(DomainEvent::BuildCreated {
            build_id: id,
            pipeline_id,
            project_id,
            number,
            created_at: now,
        });

        build
    }

    /// Set the build parameters
    #[must_use]
    pub fn with_parameters(mut self, parameters: HashMap<String, String>) -> Self {
        self.parameters = parameters;
        self
    }

    /// Check that the build names what to build
    ///
    /// # Errors
    ///
    /// [`crate::Error::Validation`] if the branch or the commit SHA is blank.
    pub fn validate(&self) -> crate::Result<()> {
        if self.branch.trim().is_empty() {
            return Err(crate::Error::validation("Branch cannot be empty"));
        }
        if self.commit_sha.trim().is_empty() {
            return Err(crate::Error::validation("Commit SHA cannot be empty"));
        }
        Ok(())
    }

    /// Get the build ID
    pub fn id(&self) -> &BuildId {
        &self.id
    }

    /// Get the pipeline ID
    pub fn pipeline_id(&self) -> &PipelineId {
        &self.pipeline_id
    }

    /// Get the project ID
    pub fn project_id(&self) -> &ProjectId {
        &self.project_id
    }

    /// Get the build number
    pub fn number(&self) -> u64 {
        self.number
    }

    /// Get the build status
    pub fn status(&self) -> &BuildStatus {
        &self.status
    }

    /// Get the Git commit SHA
    pub fn commit_sha(&self) -> &str {
        &self.commit_sha
    }

    /// Get the Git branch
    pub fn branch(&self) -> &str {
        &self.branch
    }

    /// Get the commit message
    pub fn commit_message(&self) -> Option<&str> {
        self.commit_message.as_deref()
    }

    /// Get the commit author
    pub fn commit_author(&self) -> Option<&str> {
        self.commit_author.as_deref()
    }

    /// Get the agent the build was started on
    pub fn agent_id(&self) -> Option<&AgentId> {
        self.agent_id.as_ref()
    }

    /// Get the build parameters
    pub fn parameters(&self) -> &HashMap<String, String> {
        &self.parameters
    }

    /// Get the environment variables
    pub fn environment(&self) -> &HashMap<String, String> {
        &self.environment
    }

    /// Get the time the build started
    pub fn started_at(&self) -> Option<DateTime<Utc>> {
        self.started_at
    }

    /// Get the time the build succeeded, failed or was cancelled
    pub fn completed_at(&self) -> Option<DateTime<Utc>> {
        self.completed_at
    }

    /// Get the trigger of the build
    pub fn trigger(&self) -> &BuildTrigger {
        &self.trigger
    }

    /// Get the logs URL
    pub fn logs_url(&self) -> Option<&str> {
        self.logs_url.as_deref()
    }

    /// Get the artifacts produced by the build
    pub fn artifacts(&self) -> &[String] {
        &self.artifacts
    }

    /// Get the error message of a failed build
    pub fn error_message(&self) -> Option<&str> {
        self.error_message.as_deref()
    }

    /// Get the creation time
    pub fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    /// Get the time of the last change
    pub fn updated_at(&self) -> DateTime<Utc> {
        self.updated_at
    }

    /// Get the build duration
    pub fn duration(&self) -> Option<Duration> {
        match (self.started_at, self.completed_at) {
            (Some(start), Some(end)) => Some(end - start),
            _ => None,
        }
    }

    /// Start the build
    ///
    /// # Errors
    ///
    /// [`crate::Error::Conflict`] unless the build is pending; it is left
    /// unchanged then.
    pub fn start(&mut self, agent_id: AgentId) -> crate::Result<()> {
        let started_at = self.transition_to(BuildStatus::Running)?;
        self.agent_id = Some(agent_id.clone());
        self.started_at = Some(started_at);

        self.events.push(DomainEvent::BuildStarted {
            build_id: self.id.clone(),
            agent_id,
            started_at,
        });

        Ok(())
    }

    /// Complete the build successfully
    ///
    /// # Errors
    ///
    /// [`crate::Error::Conflict`] unless the build is running; it is left
    /// unchanged then.
    pub fn succeed(&mut self) -> crate::Result<()> {
        self.complete(BuildStatus::Success)
    }

    /// Fail the build
    ///
    /// # Errors
    ///
    /// [`crate::Error::Conflict`] unless the build is running; it is left
    /// unchanged then.
    pub fn fail(&mut self, error: String) -> crate::Result<()> {
        self.complete(BuildStatus::Failed)?;
        self.error_message = Some(error);
        Ok(())
    }

    /// Cancel the build
    ///
    /// # Errors
    ///
    /// [`crate::Error::Conflict`] unless the build is pending or running; it is
    /// left unchanged then.
    pub fn cancel(&mut self) -> crate::Result<()> {
        let cancelled_at = self.transition_to(BuildStatus::Cancelled)?;
        self.completed_at = Some(cancelled_at);

        self.events.push(DomainEvent::BuildCancelled {
            build_id: self.id.clone(),
            cancelled_at,
        });

        Ok(())
    }

    /// Finish a running build and record the event
    fn complete(&mut self, status: BuildStatus) -> crate::Result<()> {
        let completed_at = self.transition_to(status.clone())?;
        self.completed_at = Some(completed_at);

        self.events.push(DomainEvent::BuildCompleted {
            build_id: self.id.clone(),
            status,
            completed_at,
        });

        Ok(())
    }

    /// Change the status if [`BuildStatus::can_transition_to`] allows it, and
    /// return the time of the change
    fn transition_to(&mut self, next: BuildStatus) -> crate::Result<DateTime<Utc>> {
        if !self.status.can_transition_to(&next) {
            return Err(crate::Error::conflict(format!(
                "Build {} cannot change from {} to {next}",
                self.id, self.status
            )));
        }

        let now = Utc::now();
        self.status = next;
        self.updated_at = now;
        Ok(now)
    }

    /// Add a build parameter
    pub fn add_parameter(&mut self, key: String, value: String) {
        self.parameters.insert(key, value);
        self.updated_at = Utc::now();
    }

    /// Add an environment variable
    pub fn add_environment(&mut self, key: String, value: String) {
        self.environment.insert(key, value);
        self.updated_at = Utc::now();
    }

    /// Add an artifact
    pub fn add_artifact(&mut self, path: String) {
        if !self.artifacts.contains(&path) {
            self.artifacts.push(path);
            self.updated_at = Utc::now();
        }
    }

    /// Set commit details
    pub fn set_commit_details(&mut self, message: String, author: String) {
        self.commit_message = Some(message);
        self.commit_author = Some(author);
        self.updated_at = Utc::now();
    }

    /// Get the domain events and clear them
    pub fn take_events(&mut self) -> Vec<DomainEvent> {
        std::mem::take(&mut self.events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_build() -> Build {
        Build::new(
            PipelineId::new(),
            ProjectId::new(),
            1,
            "abc123".to_string(),
            "main".to_string(),
            BuildTrigger::Manual {
                user_id: "user123".to_string(),
            },
        )
    }

    #[test]
    fn test_new_build() {
        let build = create_test_build();

        assert_eq!(build.number(), 1);
        assert_eq!(build.status(), &BuildStatus::Pending);
        assert_eq!(build.branch, "main");
        assert_eq!(build.commit_sha, "abc123");
        assert_eq!(build.events.len(), 1);
    }

    #[test]
    fn test_build_lifecycle() {
        let mut build = create_test_build();
        let agent_id = AgentId::new();

        // Start build
        assert!(build.start(agent_id.clone()).is_ok());
        assert_eq!(build.status(), &BuildStatus::Running);
        assert_eq!(build.agent_id, Some(agent_id));
        assert!(build.started_at.is_some());

        // Complete build
        assert!(build.succeed().is_ok());
        assert_eq!(build.status(), &BuildStatus::Success);
        assert!(build.completed_at.is_some());
        assert!(build.duration().is_some());
    }

    #[test]
    fn test_build_failure() {
        let mut build = create_test_build();
        let agent_id = AgentId::new();

        assert!(build.start(agent_id).is_ok());
        assert!(build.fail("Test error".to_string()).is_ok());

        assert_eq!(build.status(), &BuildStatus::Failed);
        assert_eq!(build.error_message, Some("Test error".to_string()));
        assert!(build.completed_at.is_some());
    }

    #[test]
    fn test_build_cancellation() {
        let mut build = create_test_build();

        // Can cancel pending build
        assert!(build.cancel().is_ok());
        assert_eq!(build.status(), &BuildStatus::Cancelled);

        // Cannot cancel completed build
        let mut build = create_test_build();
        let agent_id = AgentId::new();
        assert!(build.start(agent_id).is_ok());
        assert!(build.succeed().is_ok());
        assert!(build.cancel().is_err());
    }

    #[test]
    fn test_build_parameters() {
        let mut build = create_test_build();

        build.add_parameter("VERSION".to_string(), "1.0.0".to_string());
        build.add_parameter("ENV".to_string(), "production".to_string());

        assert_eq!(build.parameters.len(), 2);
        assert_eq!(build.parameters.get("VERSION"), Some(&"1.0.0".to_string()));
    }

    #[test]
    fn test_build_artifacts() {
        let mut build = create_test_build();

        build.add_artifact("/path/to/artifact1".to_string());
        build.add_artifact("/path/to/artifact2".to_string());

        assert_eq!(build.artifacts.len(), 2);

        // Duplicate artifacts should not be added
        build.add_artifact("/path/to/artifact1".to_string());
        assert_eq!(build.artifacts.len(), 2);
    }

    /// A build in each status, with no pending events.
    fn build_in(status: &BuildStatus) -> Build {
        let mut build = create_test_build();
        if !matches!(status, BuildStatus::Pending | BuildStatus::Cancelled) {
            build.start(AgentId::new()).unwrap();
        }
        match status {
            BuildStatus::Pending | BuildStatus::Running => {}
            BuildStatus::Success => build.succeed().unwrap(),
            BuildStatus::Failed => build.fail("broken".to_string()).unwrap(),
            BuildStatus::Cancelled => build.cancel().unwrap(),
        }
        build.take_events();
        assert_eq!(build.status(), status);
        build
    }

    #[test]
    fn test_transitions_follow_the_status_and_rejected_ones_change_nothing() {
        use BuildStatus::{Cancelled, Failed, Pending, Running, Success};
        type Operation = fn(&mut Build) -> crate::Result<()>;
        let operations: [(BuildStatus, &str, Operation); 4] = [
            (Running, "build.started", |b| b.start(AgentId::new())),
            (Success, "build.completed", Build::succeed),
            (Failed, "build.completed", |b| b.fail("new".to_string())),
            (Cancelled, "build.cancelled", Build::cancel),
        ];

        for from in [Pending, Running, Success, Failed, Cancelled] {
            for (to, event_type, operation) in &operations {
                let mut build = build_in(&from);
                // Covers every field, the pending events included.
                let before = serde_json::to_value(&build).unwrap();

                let result = operation(&mut build);

                if from.can_transition_to(to) {
                    assert!(result.is_ok(), "{from} -> {to}: {result:?}");
                    assert_eq!(build.status(), to);
                    let events = build.take_events();
                    assert_eq!(events.len(), 1, "{from} -> {to}");
                    assert_eq!(events[0].event_type(), *event_type);
                } else {
                    assert!(
                        matches!(result, Err(crate::Error::Conflict(_))),
                        "{from} -> {to}: {result:?}"
                    );
                    assert_eq!(serde_json::to_value(&build).unwrap(), before);
                }
            }
        }
    }

    #[test]
    fn test_debug_output_hides_the_api_token() {
        let mut build = create_test_build();
        build.trigger = BuildTrigger::Api {
            token: "s3cret".to_string(),
        };

        let debug = format!("{build:?}");

        assert!(!debug.contains("s3cret"), "{debug}");
        assert!(debug.contains("[redacted]"), "{debug}");
    }

    #[test]
    fn test_invalid_state_transitions() {
        let mut build = create_test_build();

        // Cannot succeed without starting
        assert!(build.succeed().is_err());

        // Cannot fail without starting
        assert!(build.fail("error".to_string()).is_err());

        // Cannot start twice
        let agent_id = AgentId::new();
        assert!(build.start(agent_id.clone()).is_ok());
        assert!(build.start(agent_id).is_err());
    }
}
