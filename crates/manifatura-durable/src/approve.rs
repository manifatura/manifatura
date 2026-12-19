use std::fmt;
use std::sync::Arc;

use manifatura_core::{SessionId, ToolCall, ToolResult};
use serde_json::json;

use crate::durable::{Gate, GateDecision};
use crate::journal::{Journal, JournalError, PendingWait, WaitDecision};

/// Process-surviving approvals backed by a [`Journal`].
///
/// Unlike `actions::Approvals` (which holds pending requests in memory while a turn awaits),
/// `DurableApprovals` suspends the turn via [`GateDecision::Suspend`] and stores the pending
/// request in the [`Journal`]. Any process can later list and answer it, then call
/// [`Session::resume`](manifatura_core::Session::resume).
#[derive(Clone)]
pub struct DurableApprovals {
    journal: Arc<dyn Journal>,
}

impl fmt::Debug for DurableApprovals {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DurableApprovals").finish_non_exhaustive()
    }
}

impl DurableApprovals {
    /// Creates a durable approvals coordinator backed by `journal`.
    pub fn new(journal: Arc<dyn Journal>) -> Self {
        Self { journal }
    }

    /// Returns a [`Gate`] for [`Durable::gate`](crate::Durable::gate) that suspends any tool call
    /// matching `predicate` with suspension `kind` and the tool's name and input as its payload.
    pub fn gate_by<F>(&self, predicate: F, kind: impl Into<String>) -> Gate
    where
        F: Fn(&ToolCall) -> bool + Send + Sync + 'static,
    {
        let kind = kind.into();
        Gate::new(move |call, _cx| {
            if predicate(call) {
                GateDecision::Suspend {
                    kind: kind.clone(),
                    data: json!({
                        "tool": call.name,
                        "input": call.input,
                    }),
                }
            } else {
                GateDecision::Allow
            }
        })
    }

    /// Lists all pending waits, optionally filtered to one `session`.
    pub async fn pending(
        &self,
        session: Option<&SessionId>,
    ) -> Result<Vec<PendingWait>, JournalError> {
        self.journal.list_waiting(session).await
    }

    /// Looks up one pending wait by `token`.
    pub async fn find(&self, token: &str) -> Result<Option<PendingWait>, JournalError> {
        self.journal.find_wait(token).await
    }

    /// Approves the suspended call identified by `token`, allowing it to execute when the session
    /// resumes. Returns the [`PendingWait`] metadata (including its `SessionId`).
    pub async fn allow(&self, token: &str) -> Result<PendingWait, JournalError> {
        self.journal.answer_wait(token, WaitDecision::Allow).await
    }

    /// Denies the suspended call identified by `token` with `reason`.
    pub async fn deny(
        &self,
        token: &str,
        reason: impl Into<String>,
    ) -> Result<PendingWait, JournalError> {
        self.journal
            .answer_wait(
                token,
                WaitDecision::Deny {
                    reason: reason.into(),
                },
            )
            .await
    }

    /// Resolves the suspended call identified by `token` with an explicit `result` without running
    /// the tool on resume.
    pub async fn supply_result(
        &self,
        token: &str,
        result: ToolResult,
    ) -> Result<PendingWait, JournalError> {
        self.journal
            .answer_wait(token, WaitDecision::Result { result })
            .await
    }
}
