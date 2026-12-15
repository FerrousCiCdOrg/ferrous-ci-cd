//! What the coordinator reports while a run executes, for the run state
//! (#100) and clients to record.
//!
//! The scheduler persists nothing itself: it hands every transition to an
//! [`ExecutionObserver`](super::ports::ExecutionObserver). #100 implements the
//! port with the run aggregate and its event log; [`InMemoryObserver`] keeps
//! the events in memory.

use super::attempt::AttemptOutcome;
use super::plan::JobKey;
use super::ports::ExecutionObserver;
use super::scheduling::{JobOutcome, RunStatus};
use async_trait::async_trait;
use std::sync::Mutex;

/// One transition of a run, in the order it happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionEvent {
    /// The coordinator passed its run-level checks and is about to start
    /// jobs.
    RunStarted {
        /// The run ID the coordinator was given.
        run_id: String,
    },
    /// A job's first attempt is about to start.
    JobStarted {
        /// Plan key.
        key: JobKey,
        /// Job name.
        job: String,
    },
    /// An attempt is about to start.
    AttemptStarted {
        /// Plan key.
        key: JobKey,
        /// Job name.
        job: String,
        /// 1-based attempt number.
        attempt: u32,
    },
    /// An attempt ended (with its step outcomes).
    AttemptFinished {
        /// Plan key.
        key: JobKey,
        /// The attempt.
        outcome: AttemptOutcome,
    },
    /// A job reached a terminal state, including skipped jobs that never
    /// started.
    JobFinished {
        /// The job's outcome.
        outcome: Box<JobOutcome>,
    },
    /// Every job is terminal.
    RunFinished {
        /// The derived run status.
        status: RunStatus,
    },
}

/// The observer failed to record an event (for example a state write
/// failed). The coordinator stops starting jobs, cancels running ones and
/// ends the run with status `error`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("execution observer failed: {0}")]
pub struct ObserverError(pub String);

/// An observer that records nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopObserver;

#[async_trait]
impl ExecutionObserver for NoopObserver {
    async fn on_event(&self, _event: &ExecutionEvent) -> Result<(), ObserverError> {
        Ok(())
    }
}

/// An observer that keeps every event in memory, in order.
#[derive(Debug, Default)]
pub struct InMemoryObserver {
    events: Mutex<Vec<ExecutionEvent>>,
}

impl InMemoryObserver {
    /// An empty observer.
    pub fn new() -> Self {
        Self::default()
    }

    /// A copy of the events recorded so far.
    pub fn events(&self) -> Vec<ExecutionEvent> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl ExecutionObserver for InMemoryObserver {
    async fn on_event(&self, event: &ExecutionEvent) -> Result<(), ObserverError> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event.clone());
        Ok(())
    }
}
