//! Ferrous CI/CD - A modern CI/CD system built with Rust
//!
//! This library provides the core functionality for the Ferrous CI/CD system,
//! implementing Domain-Driven Design principles for a clean and maintainable architecture.

#![warn(clippy::all)]
#![warn(clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]
// Lint policy (Issue #118): `clippy::pedantic` stays on, but the following
// pedantic lints are allowed crate-wide because they flag documentation and
// attribute boilerplate rather than defects:
// - `must_use_candidate`: would put `#[must_use]` on nearly every getter and
//   constructor of the domain model; reserve it for APIs where dropping the
//   result is a likely bug.
// - `missing_errors_doc`: almost every fallible function returns the crate's
//   `Result`, whose error variants are documented on `crate::Error`;
//   repeating an `# Errors` section on each one adds noise, not information.
// Every other pedantic finding is fixed in place, or allowed locally next to
// the code with a justification.
#![allow(clippy::must_use_candidate)]
#![allow(clippy::missing_errors_doc)]
#![allow(missing_docs)] // TODO: Add comprehensive documentation

pub mod application;
pub mod config;
pub mod domain;
pub mod error;
pub mod infrastructure;
pub mod presentation;

// Re-export commonly used types
pub use config::Config;
pub use error::{Error, Result};

/// The current version of Ferrous CI/CD
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Initialize the Ferrous CI/CD system
///
/// This function sets up logging, loads configuration, and prepares
/// the system for use.
///
/// # Errors
///
/// Returns an error if initialization fails
///
/// # Panics
///
/// Panics if a global tracing subscriber has already been installed.
pub fn init() -> Result<()> {
    // Initialize tracing
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env().add_directive(
                "ferrous_ci_cd=info"
                    .parse()
                    .expect("static tracing directive is valid"),
            ),
        )
        .with_target(false)
        .with_thread_ids(true)
        .with_thread_names(true)
        // Logs are diagnostics: keep stdout for command output, so that
        // `pipeline emit` can be piped or redirected as pure YAML or JSON.
        .with_writer(std::io::stderr)
        .init();

    tracing::info!("Initializing Ferrous CI/CD v{}", VERSION);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_version() {
        assert!(!VERSION.is_empty());
    }

    #[tokio::test]
    async fn test_init() {
        let result = init();
        assert!(result.is_ok());
    }
}
