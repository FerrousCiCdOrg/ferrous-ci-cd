//! Build DTOs (spec 03, "Builds")

use crate::domain::entities::build::{Build, BuildTrigger};
use crate::domain::value_objects::build_status::BuildStatus;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Status of a build, in lower case when serialized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BuildStatusDto {
    /// Waiting to start.
    Pending,
    /// Running on an agent.
    Running,
    /// Completed successfully.
    Success,
    /// Completed with an error.
    Failed,
    /// Cancelled before it completed.
    Cancelled,
}

impl From<&BuildStatus> for BuildStatusDto {
    fn from(status: &BuildStatus) -> Self {
        match status {
            BuildStatus::Pending => Self::Pending,
            BuildStatus::Running => Self::Running,
            BuildStatus::Success => Self::Success,
            BuildStatus::Failed => Self::Failed,
            BuildStatus::Cancelled => Self::Cancelled,
        }
    }
}

impl From<BuildStatusDto> for BuildStatus {
    fn from(status: BuildStatusDto) -> Self {
        match status {
            BuildStatusDto::Pending => Self::Pending,
            BuildStatusDto::Running => Self::Running,
            BuildStatusDto::Success => Self::Success,
            BuildStatusDto::Failed => Self::Failed,
            BuildStatusDto::Cancelled => Self::Cancelled,
        }
    }
}

/// What triggered a build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BuildTriggerDto {
    /// A user.
    Manual {
        /// ID of the user.
        user_id: String,
    },
    /// A Git push.
    Push,
    /// A pull request.
    PullRequest {
        /// Pull request number.
        pr_number: u32,
    },
    /// A schedule.
    Schedule {
        /// Cron expression of the schedule.
        cron: String,
    },
    /// An API client. Its token is a credential and is left out on purpose.
    Api,
    /// A webhook.
    Webhook {
        /// Source of the webhook.
        source: String,
    },
}

impl From<&BuildTrigger> for BuildTriggerDto {
    fn from(trigger: &BuildTrigger) -> Self {
        match trigger {
            BuildTrigger::Manual { user_id } => Self::Manual {
                user_id: user_id.clone(),
            },
            BuildTrigger::Push => Self::Push,
            BuildTrigger::PullRequest { pr_number } => Self::PullRequest {
                pr_number: *pr_number,
            },
            BuildTrigger::Schedule { cron } => Self::Schedule { cron: cron.clone() },
            BuildTrigger::Api { token: _ } => Self::Api,
            BuildTrigger::Webhook { source } => Self::Webhook {
                source: source.clone(),
            },
        }
    }
}

/// Summary of a build, as returned in lists.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuildDto {
    /// Build ID (UUID).
    pub id: String,
    /// ID of the pipeline that is built (UUID).
    pub pipeline_id: String,
    /// ID of the project the pipeline belongs to (UUID).
    pub project_id: String,
    /// Build number, sequential per pipeline.
    pub number: u64,
    /// Current status.
    pub status: BuildStatusDto,
    /// Git commit SHA.
    pub commit_sha: String,
    /// Git branch.
    pub branch: String,
    /// Commit message, if known.
    pub commit_message: Option<String>,
    /// Commit author, if known.
    pub commit_author: Option<String>,
    /// When the build started.
    pub started_at: Option<DateTime<Utc>>,
    /// When the build succeeded, failed or was cancelled.
    pub completed_at: Option<DateTime<Utc>>,
    /// What triggered the build.
    pub trigger: BuildTriggerDto,
    /// When the build was created.
    pub created_at: DateTime<Utc>,
}

impl From<&Build> for BuildDto {
    fn from(build: &Build) -> Self {
        Self {
            id: build.id().to_string(),
            pipeline_id: build.pipeline_id().to_string(),
            project_id: build.project_id().to_string(),
            number: build.number(),
            status: build.status().into(),
            commit_sha: build.commit_sha().to_string(),
            branch: build.branch().to_string(),
            commit_message: build.commit_message().map(ToString::to_string),
            commit_author: build.commit_author().map(ToString::to_string),
            started_at: build.started_at(),
            completed_at: build.completed_at(),
            trigger: build.trigger().into(),
            created_at: build.created_at(),
        }
    }
}

/// A build with everything known about it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuildDetailsDto {
    /// The summary fields, at the same level as the others when serialized.
    #[serde(flatten)]
    pub build: BuildDto,
    /// ID of the agent the build was started on (UUID).
    pub agent_id: Option<String>,
    /// Build parameters.
    pub parameters: HashMap<String, String>,
    /// Environment variables.
    pub environment: HashMap<String, String>,
    /// Whole seconds from start to completion; `None` until both happened.
    pub duration_seconds: Option<i64>,
    /// Artifacts the build produced.
    pub artifacts: Vec<String>,
    /// Where the logs are, if recorded.
    pub logs_url: Option<String>,
    /// Why the build failed.
    pub error_message: Option<String>,
    /// When the build was last changed.
    pub updated_at: DateTime<Utc>,
}

impl From<&Build> for BuildDetailsDto {
    fn from(build: &Build) -> Self {
        Self {
            build: build.into(),
            agent_id: build.agent_id().map(ToString::to_string),
            parameters: build.parameters().clone(),
            environment: build.environment().clone(),
            duration_seconds: build.duration().map(|duration| duration.num_seconds()),
            artifacts: build.artifacts().to_vec(),
            logs_url: build.logs_url().map(ToString::to_string),
            error_message: build.error_message().map(ToString::to_string),
            updated_at: build.updated_at(),
        }
    }
}

/// One page of a project's builds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuildListDto {
    /// The builds on this page, newest first.
    pub builds: Vec<BuildDto>,
    /// Number of builds on all pages.
    pub total: u64,
    /// Page number, starting at 1.
    pub page: u32,
    /// Maximum number of builds per page.
    pub limit: u32,
}

/// Filters and paging of a build list. Filters that are left out match all
/// builds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListBuildsQuery {
    /// Only builds in this status.
    pub status: Option<BuildStatusDto>,
    /// Only builds of this pipeline (UUID).
    pub pipeline_id: Option<String>,
    /// Only builds of this branch.
    pub branch: Option<String>,
    /// Page number, starting at 1; the first page by default.
    pub page: Option<u32>,
    /// Builds per page, 1 to 100; 20 by default.
    pub limit: Option<u32>,
}

/// Request to trigger a build. The project ID is not part of the body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerBuildRequest {
    /// ID of the pipeline to build (UUID).
    pub pipeline_id: String,
    /// Git branch to build.
    pub branch: String,
    /// Git commit SHA to build.
    pub commit_sha: String,
    /// Build parameters.
    #[serde(default)]
    pub parameters: HashMap<String, String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::value_objects::{pipeline_id::PipelineId, project_id::ProjectId};
    use serde_json::json;

    fn build(trigger: BuildTrigger) -> Build {
        Build::new(
            PipelineId::new(),
            ProjectId::new(),
            1,
            "abc123".to_string(),
            "main".to_string(),
            trigger,
        )
    }

    #[test]
    fn details_serialize_as_one_flat_object() {
        let json = serde_json::to_value(BuildDetailsDto::from(&build(BuildTrigger::Push))).unwrap();

        assert_eq!(json["status"], "pending");
        assert_eq!(json["trigger"], json!({ "type": "push" }));
        assert_eq!(json["parameters"], json!({}));
        assert_eq!(json["duration_seconds"], json!(null));
        assert!(json.get("build").is_none(), "{json}");
    }

    #[test]
    fn the_api_token_is_never_exposed() {
        let build = build(BuildTrigger::Api {
            token: "s3cret".to_string(),
        });
        let details = BuildDetailsDto::from(&build);

        let json = serde_json::to_value(&details).unwrap();

        assert_eq!(json["trigger"], json!({ "type": "api" }));
        assert!(!json.to_string().contains("s3cret"), "{json}");
        assert!(!format!("{details:?}").contains("s3cret"));
    }

    #[test]
    fn trigger_request_parameters_are_optional_and_unknown_fields_rejected() {
        let body = json!({ "pipeline_id": "id", "branch": "main", "commit_sha": "abc" });
        let request: TriggerBuildRequest = serde_json::from_value(body.clone()).unwrap();
        assert!(request.parameters.is_empty());

        let mut misspelled = body;
        misspelled["params"] = json!({});
        assert!(serde_json::from_value::<TriggerBuildRequest>(misspelled).is_err());
    }
}
