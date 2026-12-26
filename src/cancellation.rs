//! Cooperative cancellation primitives.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Shared cancellation token for API callers and CLI signal handlers.
#[derive(Clone, Debug, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
    wakeup: Arc<tokio::sync::Notify>,
}

impl CancellationToken {
    /// Creates a new non-cancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks the token as cancelled.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.wakeup.notify_waiters();
    }

    pub(crate) async fn cancelled(&self) {
        // Register before checking so a concurrent cancellation cannot be missed.
        let wake = self.wakeup.notified();
        if !self.is_cancelled() {
            wake.await;
        }
    }

    // Keep cancellation-aware callers small even for nested download schedulers.
    pub(crate) fn until_cancelled<T>(
        &self,
        work: impl std::future::Future<Output = T>,
    ) -> impl std::future::Future<Output = crate::Result<T>> {
        let work = Box::pin(work);
        async move {
            tokio::select! {
                biased;
                _ = self.cancelled() => Err(crate::Error::UserCancelled),
                value = work => Ok(value),
            }
        }
    }

    /// Returns whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Returns an error when cancellation has been requested.
    pub fn check(&self) -> crate::Result<()> {
        if self.is_cancelled() {
            Err(crate::Error::UserCancelled)
        } else {
            Ok(())
        }
    }
}
