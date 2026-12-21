//! The pipeline use cases over the real text parser and the in-memory
//! repository: what a client submits, as YAML, TOML or inline JSON.

mod common;

use common::TestFixture;
use ferrous_ci_cd::application::dto::pipeline::{
    CreatePipelineRequest, PipelineDefinitionDto, UpdatePipelineRequest,
};
use ferrous_ci_cd::application::use_cases::pipeline::PipelineUseCases;
use ferrous_ci_cd::domain::pipeline_definition::PipelineFormat;
use ferrous_ci_cd::domain::value_objects::project_id::ProjectId;
use ferrous_ci_cd::infrastructure::pipeline_source::TextPipelineParser;
use ferrous_ci_cd::Error;
use rstest::rstest;
use std::sync::Arc;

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

fn use_cases(fixture: &TestFixture) -> PipelineUseCases {
    PipelineUseCases::new(
        fixture.pipeline_service.clone(),
        Arc::new(TextPipelineParser),
    )
}

fn text(format: PipelineFormat, text: &str) -> PipelineDefinitionDto {
    PipelineDefinitionDto::Text {
        format,
        text: text.to_string(),
    }
}

fn create_request(config: PipelineDefinitionDto) -> CreatePipelineRequest {
    CreatePipelineRequest {
        name: "ci".to_string(),
        description: None,
        config,
    }
}

#[tokio::test]
async fn a_pipeline_goes_through_its_whole_life() {
    let fixture = TestFixture::new().await;
    let use_cases = use_cases(&fixture);
    let project_id = ProjectId::new().to_string();

    let created = use_cases
        .create(
            &project_id,
            create_request(text(PipelineFormat::Yaml, YAML)),
        )
        .await
        .unwrap();
    let id = created.pipeline.id.clone();
    assert_eq!(use_cases.get(&id).await.unwrap(), created);

    // The TOML definition lowers to the same configuration.
    let updated = use_cases
        .update(
            &id,
            UpdatePipelineRequest {
                name: "renamed".to_string(),
                description: Some("About".to_string()),
                config: text(PipelineFormat::Toml, TOML),
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.pipeline.name, "renamed");
    assert_eq!(updated.pipeline.version, 1);
    assert_eq!(updated.config, created.config);

    let list = use_cases.list(&project_id).await.unwrap();
    assert_eq!(list.pipelines, [updated.pipeline]);
    assert_eq!(
        use_cases
            .list(&ProjectId::new().to_string())
            .await
            .unwrap()
            .pipelines,
        []
    );

    use_cases.delete(&id).await.unwrap();
    assert!(matches!(use_cases.get(&id).await, Err(Error::NotFound(_))));

    // The update did not publish `pipeline.created` a second time.
    let events = fixture.event_publisher.get_events().await;
    let types: Vec<_> = events.iter().map(|event| event.event_type()).collect();
    assert_eq!(types, ["pipeline.created"]);
}

#[rstest]
#[case::yaml_syntax(PipelineFormat::Yaml, "stages: [", "not valid yaml")]
#[case::toml_syntax(PipelineFormat::Toml, "[[stages]", "not valid toml")]
#[case::yaml_no_stages(
    PipelineFormat::Yaml,
    "triggers: [{ type: Manual }]",
    "at least one stage"
)]
#[case::toml_no_stages(
    PipelineFormat::Toml,
    "[[triggers]]\ntype = \"Manual\"",
    "at least one stage"
)]
#[case::yaml_stage_without_jobs(
    PipelineFormat::Yaml,
    "triggers: [{ type: Manual }]\nstages: [{ name: build }]",
    "at least one job"
)]
#[case::toml_stage_without_jobs(
    PipelineFormat::Toml,
    "[[triggers]]\ntype = \"Manual\"\n[[stages]]\nname = \"build\"",
    "at least one job"
)]
#[tokio::test]
async fn invalid_definitions_are_rejected_and_nothing_is_saved(
    #[case] format: PipelineFormat,
    #[case] definition: &str,
    #[case] expected: &str,
) {
    let fixture = TestFixture::new().await;
    let use_cases = use_cases(&fixture);

    let error = use_cases
        .create(
            &ProjectId::new().to_string(),
            create_request(text(format, definition)),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Validation(_)), "{error:?}");
    assert!(error.to_string().contains(expected), "{error}");
    assert_eq!(fixture.pipeline_repo.find_all().await.unwrap(), []);

    let existing = use_cases
        .create(
            &ProjectId::new().to_string(),
            create_request(text(PipelineFormat::Yaml, YAML)),
        )
        .await
        .unwrap();
    let id = existing.pipeline.id.clone();
    let error = use_cases
        .update(
            &id,
            UpdatePipelineRequest {
                name: "renamed".to_string(),
                description: None,
                config: text(format, definition),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Validation(_)), "{error:?}");
    assert_eq!(use_cases.get(&id).await.unwrap(), existing);
}

/// The request body of spec 03, `POST /projects/{project_id}/pipelines`.
const SPEC_BODY: &str = r#"{
  "name": "CI Pipeline",
  "description": "Continuous Integration Pipeline",
  "config": {
    "version": "1.0",
    "stages": [
      {
        "name": "build",
        "jobs": [
          {
            "name": "compile",
            "image": "rust:1.75",
            "commands": ["cargo build --release"]
          }
        ],
        "parallel": false
      }
    ],
    "triggers": [
      {
        "type": "Push",
        "branches": ["main", "develop"]
      }
    ]
  }
}"#;

#[tokio::test]
async fn the_api_request_bodies_are_accepted() {
    let fixture = TestFixture::new().await;
    let use_cases = use_cases(&fixture);

    let inline: CreatePipelineRequest = serde_json::from_str(SPEC_BODY).unwrap();
    let created = use_cases
        .create(&ProjectId::new().to_string(), inline)
        .await
        .unwrap();
    let response = serde_json::to_value(&created).unwrap();
    assert_eq!(response["name"], "CI Pipeline");
    assert_eq!(response["description"], "Continuous Integration Pipeline");
    assert_eq!(response["version"], 1);
    assert_eq!(
        response["config"]["stages"][0]["jobs"][0]["name"],
        "compile"
    );

    let as_text: CreatePipelineRequest = serde_json::from_value(serde_json::json!({
        "name": "ci",
        "config": { "format": "yaml", "text": YAML },
    }))
    .unwrap();
    use_cases
        .create(&ProjectId::new().to_string(), as_text)
        .await
        .unwrap();
}

#[tokio::test]
async fn an_inline_definition_is_validated_like_text() {
    let fixture = TestFixture::new().await;
    let use_cases = use_cases(&fixture);

    for (config, expected) in [
        (serde_json::json!({ "stagse": [] }), "stagse"),
        (
            serde_json::json!({ "triggers": [{ "type": "Manual" }] }),
            "at least one stage",
        ),
    ] {
        let error = use_cases
            .create(
                &ProjectId::new().to_string(),
                create_request(PipelineDefinitionDto::Inline(config)),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Validation(_)), "{error:?}");
        assert!(error.to_string().contains(expected), "{error}");
    }
    assert_eq!(fixture.pipeline_repo.find_all().await.unwrap(), []);
}

#[rstest]
#[case::unsupported_format(serde_json::json!({ "format": "xml", "text": YAML }))]
#[case::missing_format(serde_json::json!({ "text": YAML }))]
#[case::text_mixed_with_inline_fields(
    serde_json::json!({ "format": "yaml", "text": YAML, "stages": [] })
)]
#[tokio::test]
async fn a_malformed_text_definition_is_rejected_as_such(#[case] config: serde_json::Value) {
    let fixture = TestFixture::new().await;
    let request: CreatePipelineRequest =
        serde_json::from_value(serde_json::json!({ "name": "ci", "config": config })).unwrap();

    let error = use_cases(&fixture)
        .create(&ProjectId::new().to_string(), request)
        .await
        .unwrap_err();

    assert!(matches!(error, Error::Validation(_)), "{error:?}");
    assert!(error.to_string().contains("yaml, toml or json"), "{error}");
    assert_eq!(fixture.pipeline_repo.find_all().await.unwrap(), []);
}
