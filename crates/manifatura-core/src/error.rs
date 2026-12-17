//! Why a turn or a session operation failed: one variant per cause, with its facts.

use serde::Serialize;
use serde_json::Value;

use crate::record::StoreError;
use crate::types::ProviderError;

/// Why a turn or a session operation failed. `Display` gives a line for logs; an app words a
/// variant for its users itself.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Error {
    /// The store failed to read or write the session.
    Store(StoreError),
    /// The model call failed, and no [`ModelError`](crate::hook::ModelError) hook retried it.
    /// Its [`kind`](ProviderError::kind) tells a context overflow or a bad key from the rest.
    Model(ProviderError),
    /// A hook ended the turn ([`HookCx::stop`](crate::HookCx::stop)).
    Stopped(Stopped),
    /// Code the turn ran panicked: a hook, which [`Panicked::hook`] names, or a compactor or
    /// the loop itself.
    Panicked(Panicked),
    /// A compaction could not be written.
    Compaction(CompactionError),
    /// Neither the agent nor the runtime names a model.
    NoModel,
    /// A branch or fork named an entry the session doesn't have.
    NoEntry(String),
    /// A fork named an entry that is not a user message.
    NotUserMessage(String),
    /// The turn was aborted.
    Aborted,
    /// The session takes no more jobs: its worker is gone (`None`), or something panicked
    /// outside a turn, such as a `SessionStart` hook or a compaction.
    Closed(Option<Panicked>),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Store(e) => e.fmt(f),
            Error::Model(e) => write!(f, "model call failed: {}", e.message),
            Error::Stopped(s) => write!(f, "a hook stopped the turn: {}", s.kind),
            Error::Panicked(p) => p.fmt(f),
            Error::Compaction(e) => e.fmt(f),
            Error::NoModel => {
                f.write_str("no model configured: use Agent::model or RuntimeBuilder::model")
            }
            Error::NoEntry(id) => write!(f, "no entry {id}"),
            Error::NotUserMessage(id) => write!(f, "entry {id} is not a user message"),
            Error::Aborted => f.write_str("turn aborted"),
            Error::Closed(None) => f.write_str("session closed"),
            Error::Closed(Some(p)) => write!(f, "session closed: {p}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Store(e) => Some(e),
            _ => None,
        }
    }
}

impl From<StoreError> for Error {
    fn from(e: StoreError) -> Self {
        Error::Store(e)
    }
}

/// Why a hook ended a turn: a kind the hook chose, such as `"max_steps"`, and what goes with
/// it. Core reads neither.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[non_exhaustive]
pub struct Stopped {
    /// What stopped it, in the hook's own terms.
    pub kind: String,
    /// What goes with it, such as the limit reached.
    pub data: Value,
}

impl Stopped {
    /// A stop of `kind`, with `data`.
    pub fn new(kind: impl Into<String>, data: Value) -> Self {
        Self {
            kind: kind.into(),
            data,
        }
    }
}

/// Something panicked: a hook, named by its event (`Step`, `ToolResult`), or other code the
/// loop ran, and the panic's message.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[non_exhaustive]
pub struct Panicked {
    /// The hook's event, such as `Step`; `None` when it wasn't a hook.
    pub hook: Option<String>,
    /// The panic's message.
    pub message: String,
}

impl std::fmt::Display for Panicked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.hook {
            Some(hook) => write!(f, "a {hook} hook panicked: {}", self.message),
            None => write!(f, "panicked: {}", self.message),
        }
    }
}

/// Why a compaction failed.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
#[non_exhaustive]
pub enum CompactionError {
    /// The compactor failed, with its own message.
    Compactor(String),
    /// The plan keeps from a message the context doesn't have: its id.
    NoMessage(String),
}

impl std::fmt::Display for CompactionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompactionError::Compactor(m) => write!(f, "compaction failed: {m}"),
            CompactionError::NoMessage(id) => {
                write!(f, "compaction: no message {id} in the context")
            }
        }
    }
}

impl std::error::Error for CompactionError {}
