//! Cancellation signal shared between whoever requests a cancel and the runner.

use std::sync::Arc;
use tokio::sync::watch;

/// How urgently a cancellation was requested.
///
/// Levels only increase: once [`CancelLevel::Immediate`] is set, a later
/// graceful request does not lower it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CancelLevel {
    /// No cancellation requested.
    None,
    /// Terminate the running step's process group with `SIGTERM`, then
    /// `SIGKILL` after the runner's grace period (spec 08, "Cancellation and
    /// timeout").
    Graceful,
    /// Skip the grace period and kill at once (a second `SIGINT`).
    Immediate,
}

/// A cloneable cancellation token.
///
/// Every clone observes the same state. The token uses no process or file
/// types, so it can cross the [`CommandRunner`](super::ports::CommandRunner)
/// port.
#[derive(Debug, Clone)]
pub struct CancellationToken {
    state: Arc<watch::Sender<CancelLevel>>,
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancellationToken {
    /// Create a token with no cancellation requested.
    pub fn new() -> Self {
        let (sender, _receiver) = watch::channel(CancelLevel::None);
        Self {
            state: Arc::new(sender),
        }
    }

    /// Request a graceful cancellation. Idempotent.
    pub fn cancel(&self) {
        self.raise(CancelLevel::Graceful);
    }

    /// Request an immediate cancellation (no grace period). Idempotent.
    pub fn cancel_immediately(&self) {
        self.raise(CancelLevel::Immediate);
    }

    /// The current cancellation level.
    pub fn level(&self) -> CancelLevel {
        *self.state.borrow()
    }

    /// Whether any cancellation was requested.
    pub fn is_cancelled(&self) -> bool {
        self.level() >= CancelLevel::Graceful
    }

    /// Resolve once any cancellation has been requested.
    pub async fn cancelled(&self) {
        self.wait_for(CancelLevel::Graceful).await;
    }

    /// Resolve once an immediate cancellation has been requested.
    pub async fn escalated(&self) {
        self.wait_for(CancelLevel::Immediate).await;
    }

    fn raise(&self, level: CancelLevel) {
        self.state.send_if_modified(|current| {
            if *current < level {
                *current = level;
                true
            } else {
                false
            }
        });
    }

    async fn wait_for(&self, level: CancelLevel) {
        let mut receiver = self.state.subscribe();
        // The sender lives as long as `self`, so `wait_for` cannot fail with a
        // closed channel while this future is alive.
        if receiver
            .wait_for(|current| *current >= level)
            .await
            .is_err()
        {
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn levels_only_increase() {
        let token = CancellationToken::new();
        assert_eq!(token.level(), CancelLevel::None);
        assert!(!token.is_cancelled());
        token.cancel_immediately();
        token.cancel();
        assert_eq!(token.level(), CancelLevel::Immediate);
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn clones_share_state_and_wake_waiters() {
        let token = CancellationToken::new();
        let observer = token.clone();
        let waiter = tokio::spawn(async move { observer.cancelled().await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        token.cancel();
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("waiter woke up")
            .expect("waiter did not panic");
    }

    #[tokio::test]
    async fn already_cancelled_resolves_immediately() {
        let token = CancellationToken::new();
        token.cancel_immediately();
        tokio::time::timeout(Duration::from_millis(100), token.escalated())
            .await
            .expect("escalated resolves");
    }
}
