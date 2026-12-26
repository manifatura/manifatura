//! What [`Actions`](crate::Actions) consults about each call: the [`Journal`] contract, and
//! [`MemoryJournal`], one that lasts as long as the process.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use manifatura_core::{Hooks, SessionId, ToolCall, ToolCx, ToolFailure, ToolOutcome};
use serde_json::Value;

use crate::{Answer, Question};

/// Which call a record is about: its session, its batch (the entry of the assistant message it
/// came from, [`ToolCx::message_entry`](manifatura_core::ToolCx::message_entry)) and its id.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct CallKey {
    /// The session the call is in.
    pub session: SessionId,
    /// The entry of the assistant message the call came from.
    pub batch: String,
    /// The call's id.
    pub call: String,
}

impl CallKey {
    /// The call `call` of the batch `batch` in `session`.
    pub fn new(session: SessionId, batch: impl Into<String>, call: impl Into<String>) -> Self {
        Self {
            session,
            batch: batch.into(),
            call: call.into(),
        }
    }

    /// The key of the call a tool is running for; `None` when detached.
    ///
    /// It is the same each time the call starts, in any process, so its text serves as an
    /// idempotency key for a service that takes one. A session copied to another id has other
    /// keys.
    pub fn of(cx: &ToolCx) -> Option<Self> {
        let batch = cx.message_entry()?;
        Some(Self::new(cx.session_id().clone(), batch, cx.call_id()))
    }
}

impl std::fmt::Display for CallKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}/{}", self.session, self.batch, self.call)
    }
}

/// A call that completed: its outcome, before any `ToolResult` hook worded it, and what it
/// wrote through its context.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Recorded {
    /// The outcome.
    pub outcome: ToolOutcome,
    /// Its state writes, in order.
    pub state_writes: Vec<(String, Value)>,
    /// Its custom records, in order, as `(kind, data)`.
    pub custom: Vec<(String, Value)>,
}

impl Recorded {
    /// A completed call with `outcome` and no writes.
    pub fn new(outcome: ToolOutcome) -> Self {
        Self {
            outcome,
            state_writes: Vec::new(),
            custom: Vec::new(),
        }
    }
}

/// What a journal has for a call.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Found {
    /// Nothing: the call runs.
    New,
    /// It completed: its record is replayed, and it doesn't run.
    Completed(Recorded),
    /// It started and has no outcome, so it may have had effects. The journal says what
    /// happens now.
    Started(Restart),
    /// Something else is recorded under the call's key: another tool, or other input. It is
    /// never taken for this call.
    Changed,
}

/// What happens to a call that started and has no outcome.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Restart {
    /// Run it again, as for a tool that is safe to repeat.
    RunAgain,
    /// Answer in its place, such as `ToolFailure::Interrupted`.
    Answer(ToolOutcome),
}

/// Why a journal couldn't look up or write a record. [`Actions`](crate::Actions) suspends the
/// call rather than run it unrecorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalError(String);

impl JournalError {
    /// An error described by `message`.
    pub fn new(message: impl std::fmt::Display) -> Self {
        Self(message.to_string())
    }
}

impl std::fmt::Display for JournalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for JournalError {}

/// The record of calls [`Actions`](crate::Actions) consults: before a call runs, whether it
/// already did; then that it started; then what it did.
///
/// The contract, which `manifatura-testing`'s `JournalChecks` (feature `actions`) runs
/// against an implementation:
///
/// - a call nothing was recorded for is [`Found::New`];
/// - after [`record`](Self::record), the call is [`Found::Completed`] with the record
///   unchanged, writes included;
/// - after [`start`](Self::start) and before `record`, it is [`Found::Started`];
/// - a call whose name or input differs from what is recorded under its key is
///   [`Found::Changed`]; input is compared as JSON values, so the order of an object's keys
///   doesn't matter, and the order of an array's items does;
/// - sessions, and batches of a session, are kept apart.
#[async_trait]
pub trait Journal: Send + Sync + 'static {
    /// The hooks it needs in each session whose calls it keeps, which
    /// [`Actions`](crate::Actions) brings.
    fn hooks(&self) -> Hooks {
        Hooks::new()
    }

    /// What is recorded for `call` under `key`.
    async fn lookup(&self, key: &CallKey, call: &ToolCall) -> Result<Found, JournalError>;
    /// Records that `call` is about to run.
    async fn start(&self, key: &CallKey, call: &ToolCall) -> Result<(), JournalError>;
    /// Records what `call` did.
    async fn record(
        &self,
        key: &CallKey,
        call: &ToolCall,
        recorded: &Recorded,
    ) -> Result<(), JournalError>;

    /// As [`start`](Self::start), of a call allowed after someone was asked `approved`. A
    /// journal that keeps them can tell, when the call is allowed to run again after a crash,
    /// what it was approved for from what nobody was asked. Unless it does, this is `start`.
    async fn start_approved(
        &self,
        key: &CallKey,
        call: &ToolCall,
        approved: &[Question],
    ) -> Result<(), JournalError> {
        let _ = approved;
        self.start(key, call).await
    }

    /// The answer it already has to `question` about `call`, since the call last started: one
    /// given while the turn was suspended, by whoever found it waiting. An answer to another
    /// question, such as one a rule asks differently now, is none.
    /// [`Actions`](crate::Actions) asks only what has none. `None` unless it keeps answers.
    async fn answer(
        &self,
        key: &CallKey,
        call: &ToolCall,
        question: &Question,
    ) -> Result<Option<Answer>, JournalError> {
        let _ = (key, call, question);
        Ok(None)
    }
}

/// A journal in memory, for [`Actions::new`](crate::Actions::new). It lets a
/// batch resumed in the same process replay its finished calls instead of running them again;
/// a process that stops takes it along. A call found started has stopped without an outcome,
/// and is answered [`ToolFailure::Interrupted`].
///
/// It keeps one batch per session: a call from a new batch drops the session's previous one,
/// whose results the session has recorded by then.
#[derive(Debug, Default)]
pub struct MemoryJournal {
    sessions: Mutex<HashMap<SessionId, Batch>>,
}

#[derive(Debug, Default)]
struct Batch {
    id: String,
    calls: HashMap<String, Kept>,
}

#[derive(Debug)]
struct Kept {
    name: String,
    input: Value,
    recorded: Option<Recorded>,
}

impl MemoryJournal {
    /// An empty journal.
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs `f` on the batch of `key`, made new (and the session's older one dropped) when
    /// it isn't the one kept.
    fn batch<T>(&self, key: &CallKey, f: impl FnOnce(&mut Batch) -> T) -> T {
        let mut sessions = self.sessions.lock().unwrap();
        let batch = sessions.entry(key.session.clone()).or_default();
        if batch.id != key.batch {
            *batch = Batch {
                id: key.batch.clone(),
                calls: HashMap::new(),
            };
        }
        f(batch)
    }
}

#[async_trait]
impl Journal for MemoryJournal {
    async fn lookup(&self, key: &CallKey, call: &ToolCall) -> Result<Found, JournalError> {
        let sessions = self.sessions.lock().unwrap();
        let Some(kept) = sessions
            .get(&key.session)
            .filter(|b| b.id == key.batch)
            .and_then(|b| b.calls.get(&key.call))
        else {
            return Ok(Found::New);
        };
        if kept.name != call.name || kept.input != call.input {
            return Ok(Found::Changed);
        }
        Ok(match &kept.recorded {
            Some(r) => Found::Completed(r.clone()),
            None => Found::Started(Restart::Answer(Err(ToolFailure::Interrupted))),
        })
    }

    async fn start(&self, key: &CallKey, call: &ToolCall) -> Result<(), JournalError> {
        self.batch(key, |b| {
            b.calls.insert(
                key.call.clone(),
                Kept {
                    name: call.name.clone(),
                    input: call.input.clone(),
                    recorded: None,
                },
            );
        });
        Ok(())
    }

    async fn record(
        &self,
        key: &CallKey,
        call: &ToolCall,
        recorded: &Recorded,
    ) -> Result<(), JournalError> {
        self.batch(key, |b| {
            b.calls.insert(
                key.call.clone(),
                Kept {
                    name: call.name.clone(),
                    input: call.input.clone(),
                    recorded: Some(recorded.clone()),
                },
            );
        });
        Ok(())
    }
}
