//! Project entity - Represents a software project with CI/CD pipelines

use crate::domain::events::DomainEvent;
use crate::domain::repository_url::validate_repository_url;
use crate::domain::value_objects::project_id::ProjectId;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Project entity
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    /// Unique identifier
    id: ProjectId,

    /// Project name
    name: String,

    /// Project description
    description: Option<String>,

    /// Repository URL
    repository_url: String,

    /// Default branch
    default_branch: String,

    /// Project visibility
    visibility: ProjectVisibility,

    /// Project settings
    settings: ProjectSettings,

    /// Project metadata
    metadata: HashMap<String, String>,

    /// Creation timestamp
    created_at: DateTime<Utc>,

    /// Last update timestamp
    updated_at: DateTime<Utc>,

    /// Domain events
    events: Vec<DomainEvent>,
}

/// Project visibility levels
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum ProjectVisibility {
    /// Public project
    Public,
    /// Internal project (visible to authenticated users)
    Internal,
    /// Private project
    Private,
}

/// Project settings
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSettings {
    /// Auto-cancel redundant builds
    pub auto_cancel: bool,

    /// Build timeout in seconds
    pub build_timeout: u64,

    /// Maximum concurrent builds
    pub max_concurrent_builds: usize,

    /// Enable pull request builds
    pub pr_builds_enabled: bool,

    /// Protected branches
    pub protected_branches: Vec<String>,
}

impl Default for ProjectSettings {
    fn default() -> Self {
        Self {
            auto_cancel: true,
            build_timeout: 3600,
            max_concurrent_builds: 5,
            pr_builds_enabled: true,
            protected_branches: vec!["main".to_string(), "master".to_string()],
        }
    }
}

/// A partial change of a project; `None` keeps the current value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectChanges {
    /// New name
    pub name: Option<String>,

    /// New description; `Some(None)` clears it
    pub description: Option<Option<String>>,

    /// New repository URL
    pub repository_url: Option<String>,

    /// New default branch
    pub default_branch: Option<String>,

    /// New visibility
    pub visibility: Option<ProjectVisibility>,
}

impl Project {
    /// Create a new project, private and with the default settings
    ///
    /// Nothing is checked here; see [`Project::validate`].
    pub fn new(name: String, repository_url: String, default_branch: String) -> Self {
        let now = Utc::now();
        let id = ProjectId::new();

        let mut project = Self {
            id: id.clone(),
            name: name.clone(),
            description: None,
            repository_url: repository_url.clone(),
            default_branch,
            visibility: ProjectVisibility::Private,
            settings: ProjectSettings::default(),
            metadata: HashMap::new(),
            created_at: now,
            updated_at: now,
            events: Vec::new(),
        };

        project.events.push(DomainEvent::ProjectCreated {
            project_id: id,
            name,
            repository_url,
            created_at: now,
        });

        project
    }

    /// Set the description of a new project
    #[must_use]
    pub fn with_description(mut self, description: Option<String>) -> Self {
        self.description = description;
        self
    }

    /// Set the visibility of a new project
    #[must_use]
    pub fn with_visibility(mut self, visibility: ProjectVisibility) -> Self {
        self.visibility = visibility;
        self
    }

    /// Get the project ID
    pub fn id(&self) -> &ProjectId {
        &self.id
    }

    /// Get the project name
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Get the repository URL
    pub fn repository_url(&self) -> &str {
        &self.repository_url
    }

    /// Get the description
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    /// Get the default branch
    pub fn default_branch(&self) -> &str {
        &self.default_branch
    }

    /// Get the visibility
    pub fn visibility(&self) -> ProjectVisibility {
        self.visibility
    }

    /// Get the settings
    pub fn settings(&self) -> &ProjectSettings {
        &self.settings
    }

    /// Get the creation time
    pub fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    /// Get the time of the last update
    pub fn updated_at(&self) -> DateTime<Utc> {
        self.updated_at
    }

    /// Apply a partial change
    ///
    /// The update time moves only if a value differs from the current one.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::Validation`], leaving the project unchanged, if
    /// the result would be invalid (see [`Project::validate`]).
    pub fn apply(&mut self, changes: ProjectChanges) -> crate::Result<()> {
        fn set<T: PartialEq>(field: &mut T, value: Option<T>) -> bool {
            match value {
                Some(value) if *field != value => {
                    *field = value;
                    true
                }
                _ => false,
            }
        }

        let mut updated = self.clone();
        let differs = [
            set(&mut updated.name, changes.name),
            set(&mut updated.description, changes.description),
            set(&mut updated.repository_url, changes.repository_url),
            set(&mut updated.default_branch, changes.default_branch),
            set(&mut updated.visibility, changes.visibility),
        ]
        .contains(&true);
        updated.validate()?;

        if differs {
            updated.updated_at = Utc::now();
            *self = updated;
        }
        Ok(())
    }

    /// Update project settings
    pub fn update_settings(&mut self, settings: ProjectSettings) {
        self.settings = settings;
        self.updated_at = Utc::now();
    }

    /// Set project visibility
    pub fn set_visibility(&mut self, visibility: ProjectVisibility) {
        self.visibility = visibility;
        self.updated_at = Utc::now();
    }

    /// Add metadata
    pub fn add_metadata(&mut self, key: String, value: String) {
        self.metadata.insert(key, value);
        self.updated_at = Utc::now();
    }

    /// Get the domain events and clear them
    pub fn take_events(&mut self) -> Vec<DomainEvent> {
        std::mem::take(&mut self.events)
    }

    /// Validate the project
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::Validation`] if the name or default branch is
    /// blank, the name starts or ends with whitespace, or the repository URL is
    /// not allowed (see [`validate_repository_url`]).
    pub fn validate(&self) -> crate::Result<()> {
        if self.name.trim().is_empty() {
            return Err(crate::Error::validation("Project name cannot be empty"));
        }

        // Names are compared exactly, so " app" would pass as unique beside "app"
        if self.name.trim() != self.name {
            return Err(crate::Error::validation(
                "Project name cannot start or end with whitespace",
            ));
        }

        if self.default_branch.trim().is_empty() {
            return Err(crate::Error::validation("Default branch cannot be empty"));
        }

        validate_repository_url(&self.repository_url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_new_project() {
        let project = Project::new(
            "test-project".to_string(),
            "https://github.com/user/repo.git".to_string(),
            "main".to_string(),
        );

        assert_eq!(project.name(), "test-project");
        assert_eq!(project.repository_url(), "https://github.com/user/repo.git");
        assert_eq!(project.default_branch, "main");
        assert_eq!(project.visibility, ProjectVisibility::Private);
        assert_eq!(project.events.len(), 1);
    }

    #[test]
    fn test_project_settings() {
        let mut project = Project::new(
            "test".to_string(),
            "https://repo.git".to_string(),
            "main".to_string(),
        );

        let settings = ProjectSettings {
            max_concurrent_builds: 10,
            ..ProjectSettings::default()
        };

        project.update_settings(settings);
        assert_eq!(project.settings.max_concurrent_builds, 10);
    }

    fn project() -> Project {
        Project::new(
            "app".to_string(),
            "https://example.com/app.git".to_string(),
            "main".to_string(),
        )
    }

    #[test]
    fn validation_covers_name_branch_and_url() {
        project().validate().unwrap();

        for (name, url, branch) in [
            (" ", "https://example.com/app.git", "main"),
            (" app", "https://example.com/app.git", "main"),
            ("app\n", "https://example.com/app.git", "main"),
            ("app", "https://example.com/app.git", " "),
            ("app", "file:///app.git", "main"),
        ] {
            let project = Project::new(name.to_string(), url.to_string(), branch.to_string());
            assert!(matches!(
                project.validate(),
                Err(crate::Error::Validation(_))
            ));
        }
    }

    #[test]
    fn apply_changes_only_the_given_fields() {
        let mut project = project().with_description(Some("About".to_string()));

        project
            .apply(ProjectChanges {
                default_branch: Some("trunk".to_string()),
                ..ProjectChanges::default()
            })
            .unwrap();
        assert_eq!(project.default_branch(), "trunk");
        assert_eq!(project.name(), "app");
        assert_eq!(project.description(), Some("About"));

        project
            .apply(ProjectChanges {
                description: Some(None),
                ..ProjectChanges::default()
            })
            .unwrap();
        assert_eq!(project.description(), None);
    }

    #[test]
    fn apply_without_a_difference_keeps_the_update_time() {
        let mut project = project();
        let updated_at = project.updated_at();

        project
            .apply(ProjectChanges {
                name: Some("app".to_string()),
                ..ProjectChanges::default()
            })
            .unwrap();

        assert_eq!(project.updated_at(), updated_at);
    }

    #[test]
    fn a_rejected_change_leaves_the_project_as_it_was() {
        let mut project = project();

        let result = project.apply(ProjectChanges {
            name: Some("renamed".to_string()),
            repository_url: Some("https://token@example.com/app.git".to_string()),
            ..ProjectChanges::default()
        });

        assert!(matches!(result, Err(crate::Error::Validation(_))));
        assert_eq!(project.name(), "app");
        assert_eq!(project.repository_url(), "https://example.com/app.git");
    }
}
