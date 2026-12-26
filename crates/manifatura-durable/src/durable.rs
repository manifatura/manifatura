use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use manifatura_actions::{
    Action, Actions, Answer, Approver, Asked, CallKey, Found, Journal, JournalError, Question,
    Recorded, Restart,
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

type ResumeFn = Arc<dyn Fn(Resuming) -> Pin<Box<dyn Future<Output = Resume> + Send>> + Send + Sync>;

impl Resume {
    /// [`Suspend`](Self::Suspend), waiting for `kind`, with nothing more to show.
    pub fn suspend(kind: impl Into<String>) -> Self {
        Self::Suspend {
            kind: kind.into(),
            data: Value::Null,
        }
    }
}

/// Durable execution: a [`Journal`] for [`Actions`] that keeps each call in [`Storage`], so a
/// turn survives a crash or a suspension of hours without running a call twice.
///
/// Give it to [`Actions`] with [`DurableActions::durable`]: it is then
///
/// - the journal ([`Actions::journal`]): a call that completed is replayed with its writes and
///   doesn't run again; one a crash cut short does what [`Recovery`] or `on_resume` says
///   ([`Resume`]); a different call under a recorded call's id suspends. Its
///   [`hooks`](Self::hooks) come with it;
/// - the approver ([`Actions::approver`]): a call whose rules ask suspends the turn with a wait
///   kept in [`Storage`], answered from any process ([`approvals`](Self::approvals)). Every
///   rule is heard again after an answer: one that refuses now still does, and one that asks
///   something not allowed yet waits for an answer of its own. Allowing a call that recovery
///   suspended covers what it was approved for when it started. What was allowed holds for one
///   start: a call recovery runs again is asked about again. A running tool can't wait, so what one asks is refused.
///
/// With [`Actions::journal`] alone, calls are kept here and someone else answers, such as a
/// person at a prompt. What was answered here while the call waited still holds, and isn't
/// asked again.
///
/// ```
/// use manifatura_actions::{Actions, ask};
/// use manifatura_durable::{Durable, DurableActions, MemoryStorage, Recovery};
///
/// let durable = Durable::from(MemoryStorage::new())
///     .version(env!("CARGO_PKG_VERSION"))
///     .recovery(Recovery::new().retry(["read", "grep"]).max_starts(3));
/// let approvals = durable.approvals();
/// let actions = Actions::new().authorize(ask(["exec_command"])).durable(durable);
/// # let _ = (approvals, actions);
/// ```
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

    /// The hooks durable execution needs in each session, which [`Actions`] brings with it as
    /// its journal:
    ///
    /// - when the session opens, it is marked as one the journal may keep calls for;
    /// - at the start of a turn, the turn stops (`Error::Stopped`, kind `no_durable_journal`)
    ///   unless the session's runner is [`Actions`] with a `Durable` journal, and (`no_history`)
    ///   when it resumes a session with no messages, as when the session's `Store` didn't
    ///   outlive the process that asked: the call to go on with is not there;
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
                } else if cx.last_message_entry().is_none() {
                    // A prompt's own message is recorded by now, so this turn resumes nothing.
                    cx.stop(
                        "no_history",
                        json!({ "session": cx.session_id().to_string() }),
                    );
                }
            })
            .on(|e: hook::UnfinishedCalls, _cx: HookCx| async move {
                hook::UnfinishedDecision::Continue(e.tools)
            })
    }

    /// The batch of `key`, refused for a session whose hooks haven't run.
    fn batch(&self, key: &CallKey) -> Result<BatchKey, JournalError> {
        if !self.sessions.lock().unwrap().contains(&key.session) {
            return Err(JournalError::new(format!(
                "durable's hooks didn't run in session {}",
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
                let mut waiting = CallEntry::new(call, waiting, self.code.clone(), entry.starts);
                waiting.approved = entry.approved;
                self.storage
                    .record_call(&batch, &call.id, waiting)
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
        self.start_approved(key, call, &[]).await
    }

    async fn start_approved(
        &self,
        key: &CallKey,
        call: &ToolCall,
        approved: &[Question],
    ) -> Result<(), JournalError> {
        let batch = self.batch(key)?;
        let starts = self.starts(&batch, call).await? + 1;
        let mut entry = CallEntry::new(call, CallRecord::Started, self.code.clone(), starts);
        entry.approved = approved.iter().map(Into::into).collect();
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
        let started = self.entry(&batch, call).await?.filter(|e| e.is_for(call));
        let starts = started.as_ref().map_or(0, |e| e.starts);
        let mut entry = CallEntry::new(call, outcome_record(recorded), self.code.clone(), starts);
        entry.approved = started.map(|e| e.approved).unwrap_or_default();
        self.storage
            .record_call(&batch, &call.id, entry)
            .await
            .map_err(error)
    }

    async fn answer(
        &self,
        key: &CallKey,
        call: &ToolCall,
        question: &Question,
    ) -> Result<Option<Answer>, JournalError> {
        let entry = self.entry(&self.batch(key)?, call).await?;
        Ok(entry
            .filter(|e| e.is_for(call))
            .and_then(|e| e.answer(question)))
    }
}

/// What a wait shows of `question`, for whoever answers it.
fn shown(action: &Action, question: &Question) -> Value {
    let r = &question.request;
    json!({
        "tool": action.name,
        "input": action.input,
        "reason": r.reason,
        "agent": r.agent,
        "scope": r.scope,
        "grants": r.grants,
        "places": r.places,
    })
}

/// Answers kept in [`Storage`]: a question about a call suspends the turn until someone
/// answers its wait, from any process. A tool can't stop halfway to wait, so what one asks
/// while it runs is refused.
#[async_trait]
impl Approver for Durable {
    async fn ask(&self, action: &Action, questions: &[Question], cx: &HookCx) -> Asked {
        let (Some(id), Some(message)) = (&action.call_id, cx.last_message_entry()) else {
            let why = "it needs approval, and nobody can be asked while a tool runs";
            return Asked::Answered(vec![Answer::Deny(Some(why.into()))]);
        };
        let call = ToolCall {
            id: id.clone(),
            name: action.name.clone(),
            input: action.input.clone(),
        };
        let batch = BatchKey::new(cx.session_id().clone(), message);
        let failed = |e: StorageError| Asked::Suspend {
            kind: "journal".into(),
            data: json!({ "error": e.to_string() }),
        };
        let kept = match self.storage.load_batch(&batch).await {
            Ok(mut calls) => calls.remove(id).filter(|e| e.is_for(&call)),
            Err(e) => return failed(e),
        };
        // `Actions` asks only what its journal has no answer to; with another journal, the
        // answers are still here.
        let mut answers = Vec::new();
        let mut open = None;
        for q in questions {
            match kept.as_ref().and_then(|e| e.answer(q)) {
                Some(answer) => answers.push(answer),
                None => {
                    open = Some(q);
                    break;
                }
            }
        }
        let Some(question) = open else {
            return Asked::Answered(answers);
        };

        let token = new_id();
        let kind = question.kind.clone();
        let data = shown(action, question);
        let payload = wait_payload(&token, &call, &data);
        let waiting = CallRecord::Waiting {
            token,
            kind: kind.clone(),
            data,
        };
        let starts = kept.as_ref().map_or(0, |e| e.starts);
        let mut entry = CallEntry::new(&call, waiting, self.code.clone(), starts);
        // What was allowed since the call last started stays allowed, as it was answered.
        for (shown, answer) in kept.iter().flat_map(CallEntry::allowed) {
            entry.asked.push(shown.kind.clone());
            entry.shown.push(shown);
            entry.answers.push(answer);
        }
        entry.asked.push(kind.clone());
        entry.shown.push(question.into());
        match self.storage.record_call(&batch, id, entry).await {
            Ok(()) => Asked::Suspend {
                kind,
                data: payload,
            },
            Err(e) => failed(e),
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

/// What a session that resumes does with a call that finished under another
/// [`version`](Durable::version).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum VersionChange {
    /// Its outcome still holds: it is replayed.
    #[default]
    Replay,
    /// Its outcome may no longer hold, such as when what the tool gives has changed. It is
    /// decided as a call cut short: reconciled or run again where [`Recovery`] names its tool,
    /// and otherwise it waits for a person, as `changed_version`.
    Recover,
}

/// What happens to a call a crash cut short, by its tool's name. One nothing here names waits
/// for a person, as `interrupted`. One that finished is replayed, unless
/// [`on_version_change`](Self::on_version_change) says otherwise.
#[derive(Clone, Default)]
pub struct Recovery {
    retry: HashSet<String>,
    max_starts: Option<u32>,
    reconcile: HashMap<String, ResumeFn>,
    version_change: VersionChange,
}

impl fmt::Debug for Recovery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Recovery")
            .field("retry", &self.retry)
            .field("max_starts", &self.max_starts)
            .field("version_change", &self.version_change)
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

    /// What to do with a call that finished under another version of the app, as given to
    /// [`Durable::version`]. Unless set, it is replayed.
    ///
    /// Once it waits for a person, the outcome it had is no longer kept: they let it run again,
    /// refuse it, or give its result.
    pub fn on_version_change(mut self, change: VersionChange) -> Self {
        self.version_change = change;
        self
    }

    async fn decide(&self, r: Resuming) -> Resume {
        // One asked about here finished under another version: under the same it is replayed.
        if r.finished && self.version_change == VersionChange::Replay {
            return Resume::Replay;
        }
        if let Some(find) = self.reconcile.get(&r.call.name) {
            return find(r).await;
        }
        if self.retry.contains(&r.call.name) && self.max_starts.is_none_or(|n| r.starts < n) {
            return Resume::RunAgain;
        }
        Resume::Suspend {
            kind: match r.finished {
                true => "changed_version".into(),
                false => "interrupted".into(),
            },
            data: json!({ "tool": r.call.name, "input": r.call.input, "starts": r.starts }),
        }
    }
}
