//! The `pipeline` subcommands, run as the real binary.
//!
//! `pipeline emit` is meant to be piped or redirected (`> pipeline.json`), so its
//! stdout must hold the serialized IR and nothing else: logs and diagnostics go
//! to stderr.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use ferrous_ci_cd::domain::value_objects::pipeline_config::PipelineConfig;
use ferrous_ci_cd::infrastructure::pipeline_source;

fn manifest_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(relative)
}

/// Run the binary with `args`, asserting that it succeeds.
fn run(args: &[&str]) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_ferrous-ci-cd"))
        .args(args)
        // Ask for the most verbose logging, so a log line that leaks onto
        // stdout cannot go unnoticed.
        .env("RUST_LOG", "trace")
        .output()
        .expect("the ferrous-ci-cd binary should start");

    assert!(
        output.status.success(),
        "`ferrous-ci-cd {}` failed with {}\nstderr:\n{}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn stdout(output: &Output) -> &str {
    std::str::from_utf8(&output.stdout).expect("stdout should be UTF-8")
}

#[test]
fn emit_json_prints_only_the_ir_on_stdout() {
    let source = manifest_path("examples/pipeline.yaml");
    let output = run(&[
        "pipeline",
        "emit",
        source.to_str().expect("the path should be UTF-8"),
        "--format",
        "json",
    ]);

    let emitted: PipelineConfig = serde_json::from_str(stdout(&output)).unwrap_or_else(|error| {
        panic!(
            "stdout should be pure JSON: {error}\nstdout:\n{}",
            stdout(&output)
        )
    });
    let expected = pipeline_source::from_path(&source).expect("the example should load");

    assert_eq!(emitted, expected);
}

#[test]
fn emit_yaml_prints_only_the_ir_on_stdout() {
    let source = manifest_path("examples/pipeline.toml");
    let output = run(&[
        "pipeline",
        "emit",
        source.to_str().expect("the path should be UTF-8"),
        "--format",
        "yaml",
    ]);

    let emitted: PipelineConfig = serde_yaml::from_str(stdout(&output)).unwrap_or_else(|error| {
        panic!(
            "stdout should be pure YAML: {error}\nstdout:\n{}",
            stdout(&output)
        )
    });
    let expected = pipeline_source::from_path(&source).expect("the example should load");

    assert_eq!(emitted, expected);
}

#[test]
fn emitting_twice_prints_the_same_bytes() {
    let source = manifest_path("tests/fixtures/environment.yaml");
    let source = source.to_str().expect("the path should be UTF-8");

    for format in ["json", "yaml"] {
        let args = ["pipeline", "emit", source, "--format", format];
        let first = run(&args);
        let second = run(&args);

        assert_eq!(
            stdout(&first),
            stdout(&second),
            "`pipeline emit --format {format}` is not deterministic"
        );
    }
}

#[test]
fn a_definition_that_fails_to_load_is_named_on_stderr() {
    let missing = manifest_path("tests/fixtures/does-not-exist.yaml");
    let missing = missing.to_str().expect("the path should be UTF-8");

    let output = Command::new(env!("CARGO_BIN_EXE_ferrous-ci-cd"))
        .args(["pipeline", "validate", missing])
        .output()
        .expect("the ferrous-ci-cd binary should start");

    // Spec 08, "CLI exit codes": 3 for an invalid or missing definition.
    assert_eq!(
        output.status.code(),
        Some(3),
        "validating a missing file should fail with exit code 3"
    );
    assert!(
        output.stdout.is_empty(),
        "nothing should reach stdout on failure"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(missing),
        "the error should name the file:\n{stderr}"
    );
}
