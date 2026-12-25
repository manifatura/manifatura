use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use manifatura_actions::{
    Action, Actions, Answer, Approver, Asked, Authorization, Authorize, CallKey, Found, Journal,
    JournalError, Question, Recorded, Restart,
};
use manifatura_core::{HookCx, Hooks, SessionId, ToolCall, ToolFailure, hook, new_id};
use serde_json::{Value, json};

use crate::storage::{
    BatchKey, CallEntry, CallRecord, PendingWait, Storage, StorageError, WaitDecision,
};

/// A call [`Durable`] found kept when a batch resumes, which the app decides: one that
/// started and has no outcome, as after a crash, or one that finished under code other than
/// this (see [`Durable::new`]).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Resuming {
    /// Where the call is: its session, batch and id, such as for finding a mark the tool left
    /// on what it made.
    pub key: CallKey,
    /// The call.
    pub call: ToolCall,
    /// Whether its outcome is kept; `false` when it started and has none.
    pub finished: bool,
    /// The app's identity for the code that recorded it; `None` when none was given.
    pub code: Option<String>,
    /// How many times it started, across processes: a call that brings its process down
    /// each time it runs starts again and again.
    pub starts: u32,
}

/// What [`Durable`] does with a call it found when a batch resumes ([`Resuming`]).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Resume {
    /// Answer with its kept outcome. A call with none is answered
    /// [`ToolFailure::Interrupted`].
    Replay,
    /// Ask about it and run it again: for tools that are safe to repeat.
    RunAgain,
    /// Don't run it; refuse it with `reason`, so the model decides what next.
    Deny(String),
    /// Suspend the turn with a wait kept in [`Storage`], so a person can say whether to run it
    /// again, refuse it, or give its result.
    Suspend {
        /// What it waits for (for example, `"interrupted"`).
        kind: String,
        /// What to show the person.
        data: Value,
    },
    /// Answer it with what the app found out, such as by asking the system it wrote to:
    /// kept as its outcome under this code, with the state writes and custom records given,
    /// and replayed from then on.
    Answer(Recorded),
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

type ResumeFn = Arc<dyn Fn(Resuming) -> Pin<Box<dyn Future<Output = Resume> + Send>> + Send + Sync>;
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
/// - as the journal of the runtime's [`Actions`] runner ([`Actions::new`]): a call that
///   completed is replayed with its writes and doesn't run again; one that started before a
///   crash and has no outcome, or finished under other code, does what `on_resume` says
///   ([`Resume`]); a different call under a recorded call's id suspends;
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
    code: Option<String>,
    on_resume: ResumeFn,
    /// The sessions whose hooks have run in this process.
    sessions: Arc<Mutex<HashSet<SessionId>>>,
}

impl fmt::Debug for Durable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Durable").finish_non_exhaustive()
    }
}

impl Durable {
    /// Durable execution kept in `storage`, which can be shared, such as with
    /// [`DurableApprovals`](crate::DurableApprovals).
    ///
    /// `code` is the app's identity for the code running now, such as its version: each call
    /// is kept with it. `on_resume` decides each call a resuming batch finds kept that started
    /// and has no outcome, as after a crash, and, when `code` is given, each call that
    /// finished under another identity. A call that finished under the same one is replayed.
    ///
    /// `on_resume` is async, so it can find out what a call did before deciding, such as
    /// asking the system it wrote to, and answer with that ([`Resume::Answer`]). How long it
    /// may take is the app's to bound; an aborted turn stops it, and the call is asked about
    /// again on the next resume.
    ///
    /// ```
    /// # use std::sync::Arc;
    /// use manifatura_durable::{Durable, MemoryStorage, Resume};
    ///
    /// let durable = Durable::new(
    ///     Arc::new(MemoryStorage::new()),
    ///     Some(env!("CARGO_PKG_VERSION").into()),
    ///     |r| async move {
    ///         match (r.finished, r.call.name.as_str()) {
    ///             // Finished under other code: what it did still holds.
    ///             (true, _) => Resume::Replay,
    ///             // Safe to repeat, unless it keeps bringing the process down.
    ///             (false, "read" | "grep") if r.starts < 3 => Resume::RunAgain,
    ///             _ => Resume::Suspend {
    ///                 kind: "interrupted".into(),
    ///                 data: serde_json::json!({ "tool": r.call.name, "input": r.call.input }),
    ///             },
    ///         }
    ///     },
    /// );
    /// # let _ = durable;
    /// ```
    pub fn new<F, Fut>(storage: Arc<dyn Storage>, code: Option<String>, on_resume: F) -> Self
    where
        F: Fn(Resuming) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Resume> + Send + 'static,
    {
        Self {
            storage,
            code,
            on_resume: Arc::new(move |r| Box::pin(on_resume(r))),
            sessions: Arc::default(),
        }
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

    /// [`Authorize`] hooks asking every one of `gates` about each tool call before it runs. One
    /// that refuses decides, whatever the others say; otherwise the first that suspends does.
    /// A suspension is kept in [`Storage`] as a [`PendingWait`]; once answered
    /// ([`answer`](Self::answer)), resuming the session refuses the call, answers it with the
    /// result given, or, when it was allowed, asks the gates again. A gate that refuses now
    /// still does. One that suspends for a kind already allowed lets the call pass; one that
    /// suspends for another kind waits for an answer of its own. So gates that wait for the
    /// same kind share one answer.
    ///
    /// Allowing a call that `on_resume` suspended ([`Resume::Suspend`]) allows every kind. What
    /// was allowed holds for one start: a call run again after a crash is asked about again.
    ///
    /// Gates decide tool calls
    /// only, not what a tool asks about while it runs. They include
    /// [`manifatura_actions::required`].
    pub fn gates(&self, gates: impl IntoIterator<Item = Gate>) -> Hooks {
        let gates: Arc<Vec<Gate>> = Arc::new(gates.into_iter().collect());
        let storage = self.storage.clone();
        let code = self.code.clone();
        Hooks::new()
            .on(move |e: Authorize, cx: HookCx| {
                let (gates, storage, code) = (gates.clone(), storage.clone(), code.clone());
                async move { gate(&gates, storage.as_ref(), code, &e.action, &cx).await }
            })
            .and(manifatura_actions::required())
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

    /// How many times `call` started, as kept; `0` for one not kept, or another call kept
    /// under its id.
    async fn starts(&self, batch: &BatchKey, call: &ToolCall) -> Result<u32, JournalError> {
        Ok(self
            .entry(batch, call)
            .await?
            .filter(|e| e.is_for(call))
            .map_or(0, |e| e.starts))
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

/// How `recorded` is kept.
fn outcome_record(recorded: &Recorded) -> CallRecord {
    match &recorded.outcome {
        Ok(result) => CallRecord::Completed {
            result: result.clone(),
            state_writes: recorded.state_writes.clone(),
            custom: recorded.custom.clone(),
        },
        Err(failure) => CallRecord::Failed {
            failure: failure.clone(),
        },
    }
}

/// The outcome kept for a finished `record`; `None` for one that hasn't finished.
fn finished(record: &CallRecord) -> Option<Recorded> {
    match record {
        CallRecord::Completed {
            result,
            state_writes,
            custom,
        } => {
            let mut r = Recorded::new(Ok(result.clone()));
            r.state_writes = state_writes.clone();
            r.custom = custom.clone();
            Some(r)
        }
        CallRecord::Failed { failure } => Some(Recorded::new(Err(failure.clone()))),
        CallRecord::Answered {
            decision: WaitDecision::Deny { reason },
            ..
        } => Some(Recorded::new(Err(ToolFailure::Denied {
            reason: reason.clone(),
        }))),
        CallRecord::Answered {
            decision: WaitDecision::Result { result },
            ..
        } => Some(Recorded::new(Ok(result.clone()))),
        _ => None,
    }
}

#[async_trait]
impl Journal for Durable {
    fn hooks(&self) -> Hooks {
        Durable::hooks(self)
    }

    async fn lookup(&self, key: &CallKey, call: &ToolCall) -> Result<Found, JournalError> {
        let batch = self.batch(key)?;
        let Some(entry) = self.entry(&batch, call).await? else {
            return Ok(Found::New);
        };
        if !entry.is_for(call) {
            return Ok(Found::Changed);
        }
        let kept = finished(&entry.record);
        match (&entry.record, &kept) {
            // Still waiting: suspended again on the same wait, whoever asked for it.
            (CallRecord::Waiting { token, kind, data }, _) => {
                return Ok(Found::Started(Restart::Answer(Err(
                    ToolFailure::Suspended {
                        kind: kind.clone(),
                        data: wait_payload(token, call, data),
                    },
                ))));
            }
            // Allowed: asked about again, so what refuses it now still does.
            (CallRecord::Answered { .. }, None) => return Ok(Found::New),
            // Finished under this code, or with no identity to compare: replayed.
            (_, Some(r)) if self.code.is_none() || entry.code == self.code => {
                return Ok(Found::Completed(r.clone()));
            }
            _ => {}
        }
        let resuming = Resuming {
            key: key.clone(),
            call: call.clone(),
            finished: kept.is_some(),
            code: entry.code.clone(),
            starts: entry.starts,
        };
        Ok(match (self.on_resume)(resuming).await {
            Resume::Replay => match kept {
                Some(r) => Found::Completed(r),
                None => Found::Started(Restart::Answer(Err(ToolFailure::Interrupted))),
            },
            Resume::RunAgain => Found::Started(Restart::RunAgain),
            Resume::Deny(reason) => {
                Found::Started(Restart::Answer(Err(ToolFailure::Denied { reason })))
            }
            Resume::Suspend { kind, data } => {
                let token = new_id();
                let payload = wait_payload(&token, call, &data);
                let waiting = CallRecord::Waiting {
                    token,
                    kind: kind.clone(),
                    data,
                };
                let entry = CallEntry::new(call, waiting, self.code.clone(), entry.starts);
                self.storage
                    .record_call(&batch, &call.id, entry)
                    .await
                    .map_err(error)?;
                Found::Started(Restart::Answer(Err(ToolFailure::Suspended {
                    kind,
                    data: payload,
                })))
            }
            Resume::Answer(recorded) => {
                let entry = CallEntry::new(
                    call,
                    outcome_record(&recorded),
                    self.code.clone(),
                    entry.starts,
                );
                self.storage
                    .record_call(&batch, &call.id, entry)
                    .await
                    .map_err(error)?;
                Found::Completed(recorded)
            }
        })
    }

    async fn start(&self, key: &CallKey, call: &ToolCall) -> Result<(), JournalError> {
        let batch = self.batch(key)?;
        let starts = self.starts(&batch, call).await? + 1;
        let entry = CallEntry::new(call, CallRecord::Started, self.code.clone(), starts);
        self.storage
            .record_call(&batch, &call.id, entry)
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
        let starts = self.starts(&batch, call).await?;
        let entry = CallEntry::new(call, outcome_record(recorded), self.code.clone(), starts);
        self.storage
            .record_call(&batch, &call.id, entry)
            .await
            .map_err(error)
    }
}

/// What `gates` say about `action`, keeping a suspension as a wait.
async fn gate(
    gates: &[Gate],
    storage: &dyn Storage,
    code: Option<String>,
    action: &Action,
    cx: &HookCx,
) -> Authorization {
    if !action.is_call() {
        return Authorization::Allow;
    }
    // Every gate is asked before anything waits, so nobody is asked about a refused call.
    let mut waits = Vec::new();
    for gate in gates {
        match (gate.f)(action, cx) {
            GateDecision::Allow => {}
            GateDecision::Deny(reason) => return Authorization::Deny(reason),
            GateDecision::Suspend { kind, data } => waits.push((kind, data)),
        }
    }
    hold(waits, storage, code, action, cx).await
}

/// Allows the call `action` when every kind in `waits` was allowed since it last started, and
/// otherwise keeps a wait for the first that wasn't.
async fn hold(
    waits: Vec<(String, Value)>,
    storage: &dyn Storage,
    code: Option<String>,
    action: &Action,
    cx: &HookCx,
) -> Authorization {
    let (Some(id), Some(entry)) = (&action.call_id, cx.last_message_entry()) else {
        return Authorization::Allow;
    };
    if waits.is_empty() {
        return Authorization::Allow;
    }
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
    let starts = kept.as_ref().map_or(0, |e| e.starts);
    // The kinds allowed since the call last started; `None` when nothing was.
    let allowed = kept.and_then(|e| match e.record {
        CallRecord::Answered {
            decision: WaitDecision::Allow,
            ..
        } => Some(e.asked),
        _ => None,
    });
    // An allowed wait with no kinds is `on_resume`'s, which covers them all.
    let passes = |kind: &String| {
        allowed
            .as_ref()
            .is_some_and(|kinds| kinds.is_empty() || kinds.contains(kind))
    };
    let Some((kind, data)) = waits.into_iter().find(|(kind, _)| !passes(kind)) else {
        return Authorization::Allow;
    };
    let token = new_id();
    let payload = wait_payload(&token, &call, &data);
    let waiting = CallRecord::Waiting {
        token,
        kind: kind.clone(),
        data,
    };
    let mut entry = CallEntry::new(&call, waiting, code, starts);
    entry.asked = allowed.unwrap_or_default();
    entry.asked.push(kind.clone());
    if let Err(e) = storage.record_call(&batch, &call.id, entry).await {
        return suspend_on(e);
    }
    Authorization::Suspend {
        kind,
        data: payload,
    }
}

/// Answers kept in [`Storage`]: a question about a call suspends the turn until someone
/// answers its wait, from any process. A tool can't stop halfway to wait, so what one asks
/// while it runs is refused.
#[async_trait]
impl Approver for Durable {
    async fn ask(&self, action: &Action, questions: &[Question], cx: &HookCx) -> Asked {
        if !action.is_call() {
            let why = "it needs approval, and nobody can be asked while a tool runs";
            return Asked::Answered(vec![Answer::Deny(Some(why.into()))]);
        }
        let waits = questions
            .iter()
            .map(|q| {
                let r = &q.request;
                let data = json!({ "tool": action.name, "input": action.input, "reason": r.reason, "agent": r.agent });
                (q.kind.clone(), data)
            })
            .collect();
        match hold(waits, self.storage.as_ref(), self.code.clone(), action, cx).await {
            Authorization::Suspend { kind, data } => Asked::Suspend { kind, data },
            _ => Asked::Answered(vec![Answer::Allow; questions.len()]),
        }
    }
}

/// `actions` over a [`Durable`]: `Actions::new().authorize(policy).durable(storage)`.
pub trait DurableActions {
    /// Keeps each call in `durable`, and the answers its rules wait for: what
    /// [`Actions::journal`] and [`Actions::approver`] do, with one `Durable`.
    fn durable(self, durable: impl Into<Durable>) -> Self;
}

impl DurableActions for Actions {
    fn durable(self, durable: impl Into<Durable>) -> Self {
        let durable = durable.into();
        self.journal(durable.clone()).approver(durable)
    }
}

impl From<Arc<dyn Storage>> for Durable {
    /// Over `storage`, with [`Recovery::new`]: nothing cut short runs again unasked.
    fn from(storage: Arc<dyn Storage>) -> Self {
        Self::new(storage, None, |_| async { Resume::Replay }).recovery(Recovery::new())
    }
}

impl From<crate::FileStorage> for Durable {
    fn from(storage: crate::FileStorage) -> Self {
        (Arc::new(storage) as Arc<dyn Storage>).into()
    }
}

impl From<crate::MemoryStorage> for Durable {
    fn from(storage: crate::MemoryStorage) -> Self {
        (Arc::new(storage) as Arc<dyn Storage>).into()
    }
}

impl Durable {
    /// The identity of the code running now, as `code` of [`new`](Self::new).
    pub fn version(mut self, version: impl Into<String>) -> Self {
        self.code = Some(version.into());
        self
    }

    /// What happens to calls cut short, as `on_resume` of [`new`](Self::new).
    pub fn recovery(mut self, recovery: Recovery) -> Self {
        let recovery = Arc::new(recovery);
        self.on_resume = Arc::new(move |r| {
            let recovery = recovery.clone();
            Box::pin(async move { recovery.decide(r).await })
        });
        self
    }

    /// The waits kept here, to list and answer.
    pub fn approvals(&self) -> crate::DurableApprovals {
        crate::DurableApprovals::new(self.storage.clone())
    }
}

/// What happens to a call a crash cut short, by its tool's name. One that finished is replayed,
/// whatever code it finished under; one nothing here names waits for a person, as
/// `interrupted`.
#[derive(Clone, Default)]
pub struct Recovery {
    retry: HashSet<String>,
    max_starts: Option<u32>,
    reconcile: HashMap<String, ResumeFn>,
}

impl fmt::Debug for Recovery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Recovery")
            .field("retry", &self.retry)
            .field("max_starts", &self.max_starts)
            .finish_non_exhaustive()
    }
}

impl Recovery {
    /// Everything cut short waits for a person.
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs the tools called `names` again: they are safe to repeat.
    pub fn retry<S: Into<String>>(mut self, names: impl IntoIterator<Item = S>) -> Self {
        self.retry.extend(names.into_iter().map(Into::into));
        self
    }

    /// Stops retrying a call that started `n` times; it waits for a person instead.
    pub fn max_starts(mut self, n: u32) -> Self {
        self.max_starts = Some(n);
        self
    }

    /// Finds out what a call to `name` did, and decides.
    pub fn reconcile<F, Fut>(mut self, name: impl Into<String>, find: F) -> Self
    where
        F: Fn(Resuming) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Resume> + Send + 'static,
    {
        let find: ResumeFn = Arc::new(move |r| Box::pin(find(r)));
        self.reconcile.insert(name.into(), find);
        self
    }

    async fn decide(&self, r: Resuming) -> Resume {
        if r.finished {
            return Resume::Replay;
        }
        if let Some(find) = self.reconcile.get(&r.call.name) {
            return find(r).await;
        }
        if self.retry.contains(&r.call.name) && self.max_starts.is_none_or(|n| r.starts < n) {
            return Resume::RunAgain;
        }
        Resume::Suspend {
            kind: "interrupted".into(),
            data: json!({ "tool": r.call.name, "input": r.call.input, "starts": r.starts }),
        }
    }
}
