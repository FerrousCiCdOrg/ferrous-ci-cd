//! Pipeline definitions as text: the formats and the port that parses them.
//!
//! The domain owns the intermediate representation ([`PipelineConfig`]) and
//! its validation. Turning text into it needs a parser library per format, so
//! that is a port, [`PipelineDefinitionParser`], implemented by infrastructure.

use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::domain::value_objects::pipeline_config::PipelineConfig;
use crate::{Error, Result};

/// A textual encoding of the pipeline IR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PipelineFormat {
    /// YAML, the default for hand-written pipeline files.
    Yaml,
    /// TOML, for projects that prefer it.
    Toml,
    /// JSON, the canonical encoding for machine-generated definitions.
    Json,
}

impl PipelineFormat {
    /// Pick a format from a file extension.
    ///
    /// Recognises `yaml`, `yml`, `toml` and `json`, case-insensitively.
    #[must_use]
    pub fn from_extension(extension: &str) -> Option<Self> {
        match extension.to_ascii_lowercase().as_str() {
            "yaml" | "yml" => Some(Self::Yaml),
            "toml" => Some(Self::Toml),
            "json" => Some(Self::Json),
            _ => None,
        }
    }

    /// Pick a format from a path's extension.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] if the path has no extension, or one that
    /// does not name a supported format.
    pub fn from_path(path: &Path) -> Result<Self> {
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .ok_or_else(|| {
                Error::validation(format!(
                    "Cannot tell the pipeline format of '{}': the file has no extension",
                    path.display()
                ))
            })?;

        Self::from_extension(extension).ok_or_else(|| {
            Error::validation(format!(
                "Unsupported pipeline format '{extension}'. Supported: yaml, yml, toml, json"
            ))
        })
    }

    /// Whether this format can be written back out.
    ///
    /// TOML is read-only. The IR nests scalars after arrays of tables, which
    /// TOML cannot represent in the order a serializer emits them, so a
    /// round-trip through TOML would not be faithful.
    #[must_use]
    pub fn is_writable(self) -> bool {
        matches!(self, Self::Yaml | Self::Json)
    }

    /// The conventional file extension for this format.
    #[must_use]
    pub fn extension(self) -> &'static str {
        match self {
            Self::Yaml => "yaml",
            Self::Toml => "toml",
            Self::Json => "json",
        }
    }
}

impl fmt::Display for PipelineFormat {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.extension())
    }
}

/// Parses the text of a pipeline definition into the validated IR.
pub trait PipelineDefinitionParser: Send + Sync {
    /// Parse and validate `text`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] for every invalid definition: text that is
    /// not well-formed in `format`, as well as a configuration that does not
    /// pass [`PipelineConfig::validate`].
    fn parse(&self, text: &str, format: PipelineFormat) -> Result<PipelineConfig>;
}
