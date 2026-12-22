//! The port that reads build logs (spec 02, "Build Logs").
//!
//! Where logs are kept is up to the execution backend, so the domain only
//! defines how they are read. No infrastructure implements this yet.

use crate::domain::value_objects::build_id::BuildId;
use async_trait::async_trait;

/// Reads the logs that builds have written.
#[async_trait]
pub trait BuildLogReader: Send + Sync {
    /// The log of a build so far, as text.
    ///
    /// A build that has written nothing has an empty log. Implementations need
    /// not know which builds exist: callers check that first.
    ///
    /// # Errors
    ///
    /// Returns an error if the log cannot be read.
    async fn read(&self, build_id: &BuildId) -> crate::Result<String>;
}
