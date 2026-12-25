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

    /// Lets the call waiting on `token` run, and later calls in the scope the wait showed for
    /// the rest of its session. A wait that showed none, such as an interrupted call's, is
    /// allowed once.
    pub async fn allow_always(&self, token: &str) -> Result<PendingWait, StorageError> {
        let (scope, _) = self.shown(token).await?;
        self.storage
            .answer_wait(token, WaitDecision::AllowAlways { scope })
            .await
    }

    /// Lets the call waiting on `token` run, and keeps the grants the wait offered beyond the
    /// session, in the first of the places it offered. Where it offered none, it is
    /// [`allow_always`](Self::allow_always).
    pub async fn allow_and_remember(&self, token: &str) -> Result<PendingWait, StorageError> {
        self.remember(token, None).await
    }

    /// As [`allow_and_remember`](Self::allow_and_remember), kept in `place`, one of the places
    /// the wait offered.
    pub async fn allow_and_remember_in(
        &self,
        token: &str,
        place: impl Into<String>,
    ) -> Result<PendingWait, StorageError> {
        self.remember(token, Some(place.into())).await
    }

    async fn remember(
        &self,
        token: &str,
        place: Option<String>,
    ) -> Result<PendingWait, StorageError> {
        let (scope, grants) = self.shown(token).await?;
        let decision = WaitDecision::AllowAndRemember {
            scope,
            grants,
            place,
        };
        self.storage.answer_wait(token, decision).await
    }

    /// The scope and the grants the wait `token` shows.
    async fn shown(&self, token: &str) -> Result<(String, Vec<String>), StorageError> {
        let wait = self.find(token).await?.ok_or_else(|| {
            StorageError::NotFound(format!("no pending wait for token `{token}`"))
        })?;
        let scope = wait.data["scope"].as_str().unwrap_or_default().to_string();
        let grants = wait.data["grants"].as_array().map_or_else(Vec::new, |g| {
            g.iter()
                .filter_map(|g| g.as_str().map(str::to_string))
                .collect()
        });
        Ok((scope, grants))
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
