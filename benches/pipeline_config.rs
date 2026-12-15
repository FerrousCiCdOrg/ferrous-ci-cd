//! Criterion benchmarks for pipeline configuration handling.
//!
//! These benchmarks cover cheap, deterministic domain code so that results are
//! stable enough to track over time in CI (`.github/workflows/benchmark.yml`).
//!
//! Run locally with:
//!
//! ```bash
//! cargo bench --bench pipeline_config -- --output-format bencher
//! ```

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, Criterion};
use ferrous_ci_cd::domain::value_objects::pipeline_config::{Job, PipelineConfig, Stage, Trigger};

/// Builds a representative pipeline with `stages` stages of `jobs_per_stage` jobs each.
fn sample_config(stages: usize, jobs_per_stage: usize) -> PipelineConfig {
    let stages = (0..stages)
        .map(|s| {
            let jobs = (0..jobs_per_stage)
                .map(|j| {
                    let mut job = Job::new(format!("job-{s}-{j}"));
                    job.set_image("rust:1".to_string());
                    job.add_command("cargo build --release".to_string());
                    job.add_command("cargo test".to_string());
                    job
                })
                .collect();
            Stage::new(format!("stage-{s}"), jobs)
        })
        .collect();

    let mut config = PipelineConfig::new(
        stages,
        vec![
            Trigger::Push {
                branches: vec!["main".to_string()],
            },
            Trigger::Manual,
        ],
    );
    config.set_environment("RUST_LOG".to_string(), "info".to_string());
    config
}

fn bench_validate(c: &mut Criterion) {
    let config = sample_config(5, 10);
    // Measure the full success path, not an early validation error.
    config.validate().expect("sample config is valid");
    c.bench_function("pipeline_config_validate_5x10", |b| {
        b.iter(|| black_box(&config).validate())
    });
}

fn bench_parse_and_validate(c: &mut Criterion) {
    let yaml = serde_yaml::to_string(&sample_config(5, 10)).expect("sample config serializes");
    c.bench_function("pipeline_config_parse_yaml_and_validate_5x10", |b| {
        b.iter(|| {
            let config: PipelineConfig =
                serde_yaml::from_str(black_box(&yaml)).expect("sample config parses");
            config.validate()
        })
    });
}

criterion_group!(benches, bench_validate, bench_parse_and_validate);
criterion_main!(benches);
