//! Pipeline DTOs (spec 03, "Pipelines")

use crate::domain::entities::pipeline::Pipeline;
use crate::domain::pipeline_definition::PipelineFormat;
use crate::domain::value_objects::pipeline_config::PipelineConfig;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Summary of a pipeline, as returned in lists.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PipelineDto {
    /// Pipeline ID (UUID).
    pub id: String,
    /// ID of the project the pipeline belongs to (UUID).
    pub project_id: String,
    /// Pipeline name.
    pub name: String,
    /// Pipeline description.
    pub description: Option<String>,
    /// Whether the pipeline is enabled.
    pub enabled: bool,
    /// Configuration version, incremented by each configuration change.
    pub version: u32,
    /// When the pipeline was created.
    pub created_at: DateTime<Utc>,
    /// When the pipeline was last changed.
    pub updated_at: DateTime<Utc>,
}

impl From<&Pipeline> for PipelineDto {
    fn from(pipeline: &Pipeline) -> Self {
        Self {
            id: pipeline.id().to_string(),
            project_id: pipeline.project_id().to_string(),
            name: pipeline.name().to_string(),
            description: pipeline.description().map(ToString::to_string),
            enabled: pipeline.is_enabled(),
            version: pipeline.version(),
            created_at: pipeline.created_at(),
            updated_at: pipeline.updated_at(),
        }
    }
}

/// A pipeline with its configuration: the summary fields plus `config`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PipelineDetailsDto {
    /// The summary fields, at the same level as `config` when serialized.
    #[serde(flatten)]
    pub pipeline: PipelineDto,
    /// The validated configuration.
    pub config: PipelineConfig,
}

impl From<&Pipeline> for PipelineDetailsDto {
    fn from(pipeline: &Pipeline) -> Self {
        Self {
            pipeline: pipeline.into(),
            config: pipeline.config().clone(),
        }
    }
}

/// The pipelines of one project.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PipelineListDto {
    /// The pipelines, oldest first.
    pub pipelines: Vec<PipelineDto>,
}

/// A pipeline definition submitted by a client. Both forms go through the
/// same parser and validation.
///
/// An object that is not exactly a `Text` deserializes as `Inline`; the use
/// cases reject it there, so no submitted field is silently dropped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum PipelineDefinitionDto {
    /// The text of a definition file.
    Text {
        /// The format `text` is written in.
        format: PipelineFormat,
        /// The definition.
        text: String,
    },
    /// The configuration inline, as a JSON object.
    Inline(serde_json::Value),
}

/// Request to create a pipeline. The project ID is not part of the body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreatePipelineRequest {
    /// Pipeline name.
    pub name: String,
    /// Pipeline description.
    #[serde(default)]
    pub description: Option<String>,
    /// Pipeline definition.
    pub config: PipelineDefinitionDto,
}

/// Request to replace a pipeline's name, description and configuration.
///
/// This is a full replacement: omitting `description` clears it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdatePipelineRequest {
    /// New pipeline name.
    pub name: String,
    /// New pipeline description; `None` clears it.
    #[serde(default)]
    pub description: Option<String>,
    /// New pipeline definition.
    pub config: PipelineDefinitionDto,
}
