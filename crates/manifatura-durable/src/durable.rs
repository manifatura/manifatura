use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use manifatura_actions::{
    Action, Actions, Authorization, Authorize, CallKey, Found, Journal, JournalError, Recorded,
    Restart,
};
use manifatura_core::{HookCx, Hooks, SessionId, ToolCall, ToolFailure, hook, new_id};
use serde_json::{Value, json};

use crate::storage::{
    BatchKey, CallEntry, CallRecord, PendingWait, Storage, StorageError, WaitDecision,
};

/// What [`Durable`] does with a call that started before a crash and has no outcome.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum CrashRecovery {
    /// Run it again: for tools that are safe to repeat.
    Retry,
    /// Don't run it again; refuse it with `reason`, so the model decides what next.
    Deny(String),
    /// Suspend the turn with a wait kept in [`Storage`], so a person can say whether to run it
    /// again, refuse it, or give its result.
    Suspend {
        /// What it waits for (for example, `"durable.interrupted"`).
        kind: String,
        /// What to show the person.
        data: Value,
    },
}

/// What a [`Gate`] says about a call.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum GateDecision {
    /// Let it run.
    Allow,
    /// Refuse it with `reason`.
    Deny(String),
    /// Suspend the turn with a wait kept in [`Storage`], answered from any process.
    Suspend {
        /// What it waits for (for example, `"approval"`).
        kind: String,
        /// What to show whoever answers.
        data: Value,
    },
}

type RecoveryFn = Arc<dyn Fn(&ToolCall) -> CrashRecovery + Send + Sync>;
type GateFn = Arc<dyn Fn(&Action, &HookCx) -> GateDecision + Send + Sync>;

/// A decision on each tool call, made before it runs; see [`Durable::gates`].
#[derive(Clone)]
pub struct Gate {
    f: GateFn,
}

impl Gate {
    /// A gate deciding with `f`.
    pub fn new<F>(f: F) -> Self
    where
        F: Fn(&Action, &HookCx) -> GateDecision + Send + Sync + 'static,
    {
        Self { f: Arc::new(f) }
    }
}

impl fmt::Debug for Gate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Gate").finish_non_exhaustive()
    }
}

/// Durable execution: a [`Journal`] for [`Actions`] that keeps each call in [`Storage`], so a
/// turn survives a crash or a suspension of hours without running a call twice.
///
/// It has two parts, each registered where it belongs:
///
/// - as the journal of the runtime's [`Actions`] runner ([`Actions::journal`]): a call that
///   completed is replayed with its writes and doesn't run again; one that started before a
///   crash and has no outcome does what [`CrashRecovery`] says; a different call under a
///   recorded call's id suspends;
/// - its [`hooks`](Self::hooks): the session's unanswered calls, after a restart, go back
///   through [`Actions`] rather than being interrupted.
///
/// Each part refuses to work without the other: a session whose runner isn't [`Actions`] with
/// a `Durable` journal stops (`no_durable_journal`), and a call in a session where the hooks
/// haven't run is suspended (`journal`).
///
/// [`gates`](Self::gates) adds waits answered from any process, such as approvals
/// ([`DurableApprovals`](crate::DurableApprovals)).
#[derive(Clone)]
pub struct Durable {
    storage: Arc<dyn Storage>,
    idempotent: Arc<HashSet<String>>,
    recovery: Option<RecoveryFn>,
    /// The sessions whose hooks have run in this process.
    sessions: Arc<Mutex<HashSet<SessionId>>>,
}

impl fmt::Debug for Durable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Durable")
            .field("idempotent", &self.idempotent)
            .field("custom_recovery", &self.recovery.is_some())
            .finish_non_exhaustive()
    }
}

impl Durable {
    /// Durable execution kept in `storage`.
    ///
    /// A call found started without an outcome after a crash suspends, with `kind`
    /// `"durable.interrupted"`, so a side effect never runs twice unasked. Name the tools safe
    /// to repeat with [`idempotent_tools`](Self::idempotent_tools), or decide with
    /// [`on_crash`](Self::on_crash).
    pub fn new(storage: impl Storage) -> Self {
        Self::with(Arc::new(storage))
    }

    /// As [`new`](Self::new), with storage that is shared, such as with
    /// [`DurableApprovals`](crate::DurableApprovals).
    pub fn with(storage: Arc<dyn Storage>) -> Self {
        Self {
            storage,
            idempotent: Arc::default(),
            recovery: None,
            sessions: Arc::default(),
        }
    }

    /// Tools that run again after a crash, as they are safe to repeat.
    pub fn idempotent_tools<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut set = (*self.idempotent).clone();
        set.extend(names.into_iter().map(Into::into));
        self.idempotent = Arc::new(set);
        self
    }

    /// Decides what happens to a call found started without an outcome after a crash, for
    /// tools [`idempotent_tools`](Self::idempotent_tools) doesn't name.
    pub fn on_crash<F>(mut self, f: F) -> Self
    where
        F: Fn(&ToolCall) -> CrashRecovery + Send + Sync + 'static,
    {
        self.recovery = Some(Arc::new(f));
        self
    }

    /// The [`Storage`].
    pub fn storage(&self) -> &Arc<dyn Storage> {
        &self.storage
    }

    /// Answers the pending wait `token`, and gives it, with the session to resume.
    pub async fn answer(
        &self,
        token: &str,
        decision: WaitDecision,
    ) -> Result<PendingWait, StorageError> {
        self.storage.answer_wait(token, decision).await
    }

    /// The pending waits, of one `session` or of all.
    pub async fn pending_waits(
        &self,
        session: Option<&SessionId>,
    ) -> Result<Vec<PendingWait>, StorageError> {
        self.storage.list_waiting(session).await
    }

    /// The hooks durable execution needs in each session:
    ///
    /// - when the session opens, it is marked as one the journal may keep calls for;
    /// - at the start of a turn, the turn stops (`Error::Stopped`, kind `no_durable_journal`)
    ///   unless the session's runner is [`Actions`] with a `Durable` journal;
    /// - unanswered calls a turn finds, after a crash or a suspension, are continued: they go
    ///   back through [`Actions`], which replays, recovers or runs each as its record says.
    pub fn hooks(&self) -> Hooks {
        let sessions = self.sessions.clone();
        Hooks::new()
            .on(move |_: hook::SessionStart, cx: HookCx| {
                sessions.lock().unwrap().insert(cx.session_id().clone());
                async {}
            })
            .on(|_: hook::TurnStart, cx: HookCx| async move {
                let durable = cx
                    .runner::<Actions>()
                    .is_some_and(|a| a.journal_as::<Durable>().is_some());
                if !durable {
                    cx.stop(
                        "no_durable_journal",
                        json!({ "session": cx.session_id().to_string() }),
                    );
                }
            })
            .on(|e: hook::UnfinishedCalls, _cx: HookCx| async move {
                hook::UnfinishedDecision::Continue(e.tools)
            })
    }

    /// [`Authorize`] hooks asking `gates`, in order, about each tool call before it runs: the
    /// first that refuses or suspends decides. A suspension is kept in [`Storage`] as a
    /// [`PendingWait`]; once answered ([`answer`](Self::answer)), resuming the session runs
    /// the call, refuses it, or answers it with the result given. Gates decide tool calls
    /// only, not what a tool asks about while it runs. They include
    /// [`manifatura_actions::required`].
    pub fn gates(&self, gates: impl IntoIterator<Item = Gate>) -> Hooks {
        let gates: Arc<Vec<Gate>> = Arc::new(gates.into_iter().collect());
        let storage = self.storage.clone();
        Hooks::new()
            .on(move |e: Authorize, cx: HookCx| {
                let (gates, storage) = (gates.clone(), storage.clone());
                async move { gate(&gates, storage.as_ref(), &e.action, &cx).await }
            })
            .and(manifatura_actions::required())
    }

    fn classify_crash(&self, call: &ToolCall) -> CrashRecovery {
        if self.idempotent.contains(&call.name) {
            return CrashRecovery::Retry;
        }
        if let Some(f) = &self.recovery {
            return f(call);
        }
        CrashRecovery::Suspend {
            kind: "durable.interrupted".into(),
            data: json!({ "input": call.input }),
        }
    }

    /// The batch of `key`, refused for a session whose hooks haven't run.
    fn batch(&self, key: &CallKey) -> Result<BatchKey, JournalError> {
        if !self.sessions.lock().unwrap().contains(&key.session) {
            return Err(JournalError::new(format!(
                "durable's hooks aren't registered in session {}",
                key.session
            )));
        }
        Ok(BatchKey::new(key.session.clone(), key.batch.clone()))
    }

    async fn entry(
        &self,
        batch: &BatchKey,
        call: &ToolCall,
    ) -> Result<Option<CallEntry>, JournalError> {
        let mut calls = self.storage.load_batch(batch).await.map_err(error)?;
        Ok(calls.remove(&call.id))
    }
}

fn error(e: StorageError) -> JournalError {
    JournalError::new(e)
}

/// What the waiting code and whoever answers get to know about a wait.
fn wait_payload(token: &str, call: &ToolCall, data: &Value) -> Value {
    json!({
        "token": token,
        "call_id": call.id,
        "tool": call.name,
        "data": data,
    })
}

#[async_trait]
impl Journal for Durable {
    async fn lookup(&self, key: &CallKey, call: &ToolCall) -> Result<Found, JournalError> {
        let batch = self.batch(key)?;
        let Some(entry) = self.entry(&batch, call).await? else {
            return Ok(Found::New);
        };
        if !entry.is_for(call) {
            return Ok(Found::Changed);
        }
        Ok(match entry.record {
            CallRecord::Completed {
                result,
                state_writes,
                custom,
            } => {
                let mut r = Recorded::new(Ok(result));
                r.state_writes = state_writes;
                r.custom = custom;
                Found::Completed(r)
            }
            CallRecord::Failed { failure } => Found::Completed(Recorded::new(Err(failure))),
            CallRecord::Answered { decision, .. } => match decision {
                WaitDecision::Deny { reason } => {
                    Found::Completed(Recorded::new(Err(ToolFailure::Denied { reason })))
                }
                WaitDecision::Result { result } => Found::Completed(Recorded::new(Ok(result))),
                // Allowed: asked about again, where the gate that waited allows it.
                _ => Found::New,
            },
            // Still waiting: the gate that waits suspends it again.
            CallRecord::Waiting { .. } => Found::New,
            CallRecord::Started => match self.classify_crash(call) {
                CrashRecovery::Retry => Found::Started(Restart::RunAgain),
                CrashRecovery::Deny(reason) => {
                    Found::Started(Restart::Answer(Err(ToolFailure::Denied { reason })))
                }
                CrashRecovery::Suspend { kind, data } => {
                    let token = new_id();
                    let payload = wait_payload(&token, call, &data);
                    let waiting = CallRecord::Waiting {
                        token,
                        kind: kind.clone(),
                        data,
                    };
                    self.storage
                        .record_call(&batch, call, waiting)
                        .await
                        .map_err(error)?;
                    Found::Started(Restart::Answer(Err(ToolFailure::Suspended {
                        kind,
                        data: payload,
                    })))
                }
            },
        })
    }

    async fn start(&self, key: &CallKey, call: &ToolCall) -> Result<(), JournalError> {
        let batch = self.batch(key)?;
        self.storage
            .record_call(&batch, call, CallRecord::Started)
            .await
            .map_err(error)
    }

    async fn record(
        &self,
        key: &CallKey,
        call: &ToolCall,
        recorded: &Recorded,
    ) -> Result<(), JournalError> {
        let batch = self.batch(key)?;
        let record = match &recorded.outcome {
            Ok(result) => CallRecord::Completed {
                result: result.clone(),
                state_writes: recorded.state_writes.clone(),
                custom: recorded.custom.clone(),
            },
            Err(failure) => CallRecord::Failed {
                failure: failure.clone(),
            },
        };
        self.storage
            .record_call(&batch, call, record)
            .await
            .map_err(error)
    }
}

/// What `gates` say about `action`, keeping a suspension as a wait.
async fn gate(
    gates: &[Gate],
    storage: &dyn Storage,
    action: &Action,
    cx: &HookCx,
) -> Authorization {
    let (Some(id), Some(entry)) = (&action.call_id, cx.last_message_entry()) else {
        return Authorization::Allow;
    };
    let call = ToolCall {
        id: id.clone(),
        name: action.name.clone(),
        input: action.input.clone(),
    };
    let batch = BatchKey::new(cx.session_id().clone(), entry);
    let suspend_on = |e: StorageError| Authorization::Suspend {
        kind: "journal".into(),
        data: json!({ "error": e.to_string() }),
    };
    let kept = match storage.load_batch(&batch).await {
        Ok(mut calls) => calls.remove(id).filter(|e| e.is_for(&call)),
        Err(e) => return suspend_on(e),
    };
    match kept.map(|e| e.record) {
        Some(CallRecord::Answered {
            decision: WaitDecision::Allow,
            ..
        }) => return Authorization::Allow,
        Some(CallRecord::Waiting { token, kind, data }) => {
            return Authorization::Suspend {
                kind,
                data: wait_payload(&token, &call, &data),
            };
        }
        _ => {}
    }
    for gate in gates {
        match (gate.f)(action, cx) {
            GateDecision::Allow => {}
            GateDecision::Deny(reason) => return Authorization::Deny(reason),
            GateDecision::Suspend { kind, data } => {
                let token = new_id();
                let payload = wait_payload(&token, &call, &data);
                let waiting = CallRecord::Waiting {
                    token,
                    kind: kind.clone(),
                    data,
                };
                if let Err(e) = storage.record_call(&batch, &call, waiting).await {
                    return suspend_on(e);
                }
                return Authorization::Suspend {
                    kind,
                    data: payload,
                };
            }
        }
    }
    Authorization::Allow
}
