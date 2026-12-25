use std::fmt;
use std::sync::Arc;

use manifatura_core::{SessionId, ToolResult};

use crate::storage::{PendingWait, Storage, StorageError, WaitDecision};

/// Approvals that outlive the process, kept in [`Storage`].
///
/// Unlike `actions::Approvals`, whose requests wait in memory while the turn waits, a question
/// put to [`Durable`](crate::Durable) suspends the turn and stays in [`Storage`]. Any process
/// can list and answer it here, then call
/// [`Session::resume`](manifatura_core::Session::resume).
#[derive(Clone)]
pub struct DurableApprovals {
    storage: Arc<dyn Storage>,
}

impl fmt::Debug for DurableApprovals {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DurableApprovals").finish_non_exhaustive()
    }
}

impl DurableApprovals {
    /// Approvals kept in `storage`, the [`Durable`](crate::Durable)'s own.
    pub fn new(storage: Arc<dyn Storage>) -> Self {
        Self { storage }
    }

    /// The pending waits, of one `session` or of all.
    pub async fn pending(
        &self,
        session: Option<&SessionId>,
    ) -> Result<Vec<PendingWait>, StorageError> {
        self.storage.list_waiting(session).await
    }

    /// The pending wait `token`, if there is one.
    pub async fn find(&self, token: &str) -> Result<Option<PendingWait>, StorageError> {
        self.storage.find_wait(token).await
    }

    /// Lets the call waiting on `token` run when its session resumes.
    pub async fn allow(&self, token: &str) -> Result<PendingWait, StorageError> {
        self.storage.answer_wait(token, WaitDecision::Allow).await
    }

    /// Refuses the call waiting on `token` with `reason`.
    pub async fn deny(
        &self,
        token: &str,
        reason: impl Into<String>,
    ) -> Result<PendingWait, StorageError> {
        let reason = reason.into();
        self.storage
            .answer_wait(token, WaitDecision::Deny { reason })
            .await
    }

    /// Answers the call waiting on `token` with `result`, without running the tool.
    pub async fn supply_result(
        &self,
        token: &str,
        result: ToolResult,
    ) -> Result<PendingWait, StorageError> {
        self.storage
            .answer_wait(token, WaitDecision::Result { result })
            .await
    }
}
