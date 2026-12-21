//! Text front-ends that lower a pipeline definition into the IR.
//!
//! [`PipelineConfig`] is the intermediate representation the rest of the system
//! agrees on. This module turns YAML, TOML and JSON text into it, and turns it
//! back into YAML or JSON. It is the counterpart of
//! [`crate::domain::pipeline_dsl`], which reaches the same IR from typed Rust:
//!
//! ```text
//! YAML  ─┐
//! TOML  ─┼─→  PipelineConfig (IR)  ─→  engine / TUI / web UI
//! Rust  ─┘         ^ serde-serializable
//!  SDK
//! ```
//!
//! Loading always validates. Whatever a definition was written in, it has
//! passed the same [`PipelineConfig::validate`] by the time anything else sees
//! it.

use std::path::Path;

use crate::domain::pipeline_definition::PipelineDefinitionParser;
use crate::domain::value_objects::pipeline_config::PipelineConfig;
use crate::{Error, Result};

pub use crate::domain::pipeline_definition::PipelineFormat;

/// [`PipelineDefinitionParser`] backed by this module's text front-ends.
#[derive(Debug, Clone, Copy, Default)]
pub struct TextPipelineParser;

impl PipelineDefinitionParser for TextPipelineParser {
    /// Parse with [`from_str`], reporting malformed text as
    /// [`Error::Validation`]: to the port's callers a syntax error is one more
    /// way for the submitted definition to be invalid, not an internal
    /// serialization failure.
    fn parse(&self, text: &str, format: PipelineFormat) -> Result<PipelineConfig> {
        from_str(text, format).map_err(|error| match error {
            Error::Serialization(message) => Error::validation(format!(
                "Pipeline definition is not valid {format}: {message}"
            )),
            other => other,
        })
    }
}

/// Parse a pipeline definition and validate it.
///
/// # Errors
///
/// Returns [`Error::Serialization`] if the text is not well-formed in the given
/// format, or [`Error::Validation`] if the resulting configuration does not pass
/// [`PipelineConfig::validate`].
pub fn from_str(text: &str, format: PipelineFormat) -> Result<PipelineConfig> {
    let config = parse(text, format)?;
    config.validate()?;
    Ok(config)
}

/// Read a pipeline definition from disk and validate it.
///
/// The format is taken from the file extension.
///
/// # Errors
///
/// Returns [`Error::Io`] if the file cannot be read, [`Error::Validation`] if
/// the extension does not name a supported format or the configuration is
/// invalid, and [`Error::Serialization`] if the text is malformed.
pub fn from_path(path: impl AsRef<Path>) -> Result<PipelineConfig> {
    let path = path.as_ref();
    let format = PipelineFormat::from_path(path)?;
    let text = std::fs::read_to_string(path)?;
    from_str(&text, format)
}

/// Serialize a pipeline configuration.
///
/// # Errors
///
/// Returns [`Error::Validation`] if the format cannot be written (see
/// [`PipelineFormat::is_writable`]), or [`Error::Serialization`] if
/// serialization fails.
pub fn to_string(config: &PipelineConfig, format: PipelineFormat) -> Result<String> {
    match format {
        PipelineFormat::Yaml => {
            serde_yaml::to_string(config).map_err(|error| Error::serialization(error.to_string()))
        }
        PipelineFormat::Json => serde_json::to_string_pretty(config)
            .map_err(|error| Error::serialization(error.to_string())),
        PipelineFormat::Toml => Err(Error::validation(
            "TOML is a read-only pipeline format; emit yaml or json instead",
        )),
    }
}

/// Parse without validating.
fn parse(text: &str, format: PipelineFormat) -> Result<PipelineConfig> {
    match format {
        PipelineFormat::Yaml => {
            serde_yaml::from_str(text).map_err(|error| Error::serialization(error.to_string()))
        }
        PipelineFormat::Toml => {
            toml::from_str(text).map_err(|error| Error::serialization(error.to_string()))
        }
        PipelineFormat::Json => {
            serde_json::from_str(text).map_err(|error| Error::serialization(error.to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    const YAML: &str = r#"
triggers: [{ type: Manual }]
stages:
  - name: build
    jobs:
      - name: compile
        commands: ["cargo build"]
"#;
    const TOML: &str = r#"
[[triggers]]
type = "Manual"

[[stages]]
name = "build"

[[stages.jobs]]
name = "compile"
commands = ["cargo build"]
"#;

    #[test]
    fn parser_lowers_yaml_and_toml_to_the_same_ir() {
        let yaml = TextPipelineParser
            .parse(YAML, PipelineFormat::Yaml)
            .unwrap();
        let toml = TextPipelineParser
            .parse(TOML, PipelineFormat::Toml)
            .unwrap();

        assert_eq!(yaml, toml);
        assert_eq!(yaml.stages[0].jobs[0].name, "compile");
    }

    #[rstest]
    #[case::yaml_syntax("stages: [", PipelineFormat::Yaml, "not valid yaml")]
    #[case::toml_syntax("[[stages]", PipelineFormat::Toml, "not valid toml")]
    #[case::json_syntax("{", PipelineFormat::Json, "not valid json")]
    #[case::yaml_unknown_field("stagse: []", PipelineFormat::Yaml, "stagse")]
    #[case::yaml_no_stages(
        "triggers: [{ type: Manual }]",
        PipelineFormat::Yaml,
        "at least one stage"
    )]
    #[case::toml_no_stages(
        "[[triggers]]\ntype = \"Manual\"",
        PipelineFormat::Toml,
        "at least one stage"
    )]
    fn parser_reports_every_invalid_definition_as_a_validation_error(
        #[case] text: &str,
        #[case] format: PipelineFormat,
        #[case] expected: &str,
    ) {
        let error = TextPipelineParser.parse(text, format).unwrap_err();

        assert!(matches!(error, Error::Validation(_)), "{error:?}");
        assert!(error.to_string().contains(expected), "{error}");
    }
}
