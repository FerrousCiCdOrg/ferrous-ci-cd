//! Project DTOs (spec 03, "Projects")

use crate::domain::entities::project::{Project, ProjectSettings, ProjectVisibility};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};

/// Who can see a project, in lower case when serialized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectVisibilityDto {
    /// Public project.
    Public,
    /// Visible to authenticated users.
    Internal,
    /// Private project.
    Private,
}

impl From<ProjectVisibility> for ProjectVisibilityDto {
    fn from(visibility: ProjectVisibility) -> Self {
        match visibility {
            ProjectVisibility::Public => Self::Public,
            ProjectVisibility::Internal => Self::Internal,
            ProjectVisibility::Private => Self::Private,
        }
    }
}

impl From<ProjectVisibilityDto> for ProjectVisibility {
    fn from(visibility: ProjectVisibilityDto) -> Self {
        match visibility {
            ProjectVisibilityDto::Public => Self::Public,
            ProjectVisibilityDto::Internal => Self::Internal,
            ProjectVisibilityDto::Private => Self::Private,
        }
    }
}

/// Summary of a project, as returned in lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectDto {
    /// Project ID (UUID).
    pub id: String,
    /// Project name, unique among projects.
    pub name: String,
    /// Project description.
    pub description: Option<String>,
    /// Repository URL, without credentials.
    pub repository_url: String,
    /// Default branch.
    pub default_branch: String,
    /// Who can see the project.
    pub visibility: ProjectVisibilityDto,
    /// When the project was created.
    pub created_at: DateTime<Utc>,
    /// When the project was last changed.
    pub updated_at: DateTime<Utc>,
}

impl From<&Project> for ProjectDto {
    fn from(project: &Project) -> Self {
        Self {
            id: project.id().to_string(),
            name: project.name().to_string(),
            description: project.description().map(ToString::to_string),
            repository_url: project.repository_url().to_string(),
            default_branch: project.default_branch().to_string(),
            visibility: project.visibility().into(),
            created_at: project.created_at(),
            updated_at: project.updated_at(),
        }
    }
}

/// A project with its settings: the summary fields plus `settings`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectDetailsDto {
    /// The summary fields, at the same level as `settings` when serialized.
    #[serde(flatten)]
    pub project: ProjectDto,
    /// The settings.
    pub settings: ProjectSettings,
}

impl From<&Project> for ProjectDetailsDto {
    fn from(project: &Project) -> Self {
        Self {
            project: project.into(),
            settings: project.settings().clone(),
        }
    }
}

/// One page of the projects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectListDto {
    /// The projects on this page, oldest first.
    pub projects: Vec<ProjectDto>,
    /// Number of projects on all pages.
    pub total: u64,
    /// Page number, starting at 1.
    pub page: u32,
    /// Maximum number of projects per page.
    pub limit: u32,
}

/// Paging of a project list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListProjectsQuery {
    /// Page number, starting at 1; the first page by default.
    pub page: Option<u32>,
    /// Projects per page, 1 to 100; 20 by default.
    pub limit: Option<u32>,
}

/// Request to create a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateProjectRequest {
    /// Project name, not used by another project.
    pub name: String,
    /// Project description.
    #[serde(default)]
    pub description: Option<String>,
    /// Repository URL, without credentials.
    pub repository_url: String,
    /// Default branch; `main` if left out.
    #[serde(default)]
    pub default_branch: Option<String>,
    /// Who can see the project; private if left out.
    #[serde(default)]
    pub visibility: Option<ProjectVisibilityDto>,
}

/// Request to change a project. A field that is left out keeps its value.
///
/// `null` clears the description; for the other fields, which always have a
/// value, it is the same as leaving them out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpdateProjectRequest {
    /// New name, not used by another project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// New description; `Some(None)`, or `null` in JSON, clears it.
    #[serde(deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub description: Option<Option<String>>,
    /// New repository URL, without credentials.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_url: Option<String>,
    /// New default branch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    /// Who can see the project from now on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<ProjectVisibilityDto>,
}

/// Deserialize a field that is present, so that `null` becomes `Some(None)`
/// while a missing field stays `None`.
#[allow(clippy::option_option)] // Three states: missing, null, a value.
fn present<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Option<String>>, D::Error> {
    Option::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn details_serialize_as_one_flat_object() {
        let project = Project::new(
            "app".to_string(),
            "https://example.com/app.git".to_string(),
            "main".to_string(),
        );

        let json = serde_json::to_value(ProjectDetailsDto::from(&project)).unwrap();

        assert_eq!(json["name"], "app");
        assert_eq!(json["visibility"], "private");
        assert_eq!(
            json["settings"],
            json!({
                "auto_cancel": true,
                "build_timeout": 3600,
                "max_concurrent_builds": 5,
                "pr_builds_enabled": true,
                "protected_branches": ["main", "master"]
            })
        );
        assert!(json.get("project").is_none(), "{json}");
    }

    #[test]
    fn an_update_tells_a_missing_description_from_null() {
        let parse = |body| serde_json::from_value::<UpdateProjectRequest>(body).unwrap();

        assert_eq!(parse(json!({})), UpdateProjectRequest::default());
        assert_eq!(
            parse(json!({ "description": null })).description,
            Some(None)
        );
        assert_eq!(
            parse(json!({ "description": "About" })).description,
            Some(Some("About".to_string()))
        );

        for request in [json!({}), json!({ "description": null })] {
            assert_eq!(
                serde_json::to_value(parse(request.clone())).unwrap(),
                request
            );
        }
    }

    #[test]
    fn unknown_fields_are_rejected() {
        assert!(serde_json::from_value::<UpdateProjectRequest>(json!({ "title": "app" })).is_err());
        assert!(serde_json::from_value::<CreateProjectRequest>(json!({
            "name": "app",
            "repository_url": "https://example.com/app.git",
            "branch": "main"
        }))
        .is_err());
    }
}
