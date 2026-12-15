//! Storage implementations
//!
//! [`run_store::FileRunStore`] keeps local run state under
//! `<workspace>/.ferrous/state/` (spec 08, "Persistence"; #100). Artifact
//! storage is #58's.

mod run_logs;
pub mod run_store;

pub use run_store::{local_host_name, FileRunStore, FileRunWriter};
