//! Session records and the [`Store`] trait.
//!
//! A session is an append-only list of [`Entry`]s. Tree entries (header, messages, state,
//! compactions, custom data) carry a `parent_id`; the context is the path from the last tree
//! entry back to the root, so branching is a new child of an earlier entry. Meta entries
//! (labels, model changes) have no parent.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::types::Message;

/// The version written in each session's header record.
pub const RECORD_VERSION: u32 = 1;

/// A session's id: any string, or a new time-ordered one from [`SessionId::new`].
///
/// A [`Store`] may refuse an id that is not [path-safe](Self::is_path_safe), as one that keeps
/// sessions in files does. The ids [`new`](Self::new) makes are.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(String);

impl SessionId {
    /// A new time-ordered id, e.g. `0199f3a2c1b4-5e1f9a07`.
    pub fn new() -> Self {
        Self(format!("{:012x}-{}", now_ms(), &new_id()[..8]))
    }

    /// The id as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether the id is safe as a file name: not empty, not starting with `.`, and only
    /// `[A-Za-z0-9._-]`.
    pub fn is_path_safe(&self) -> bool {
        !self.0.is_empty()
            && !self.0.starts_with('.')
            && self
                .0
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl From<&str> for SessionId {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

impl From<String> for SessionId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One line of a session: a record and its place in the tree.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Unique within the session.
    pub id: String,
    /// The entry this one follows; `None` for a root. Meta records have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// Milliseconds since the Unix epoch.
    pub ts: u64,
    /// What the entry holds.
    #[serde(flatten)]
    pub record: Record,
}

impl Entry {
    /// The saved conversation on the latest branch, without opening a live session.
    pub fn history(entries: &[Entry]) -> Vec<crate::Message> {
        crate::context::Live::project(entries).messages
    }

    /// A new entry after `parent_id`, with a fresh id and the current time.
    pub fn new(parent_id: Option<String>, record: Record) -> Self {
        Self {
            id: new_id(),
            parent_id,
            ts: now_ms(),
            record,
        }
    }
}

/// What an entry holds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Record {
    /// The first entry of every session.
    Header {
        /// The record format's version ([`RECORD_VERSION`]).
        v: u32,
        /// The name of the agent that started the session.
        agent: String,
        /// The session that started this one, for a session started by another
        /// ([`Session::child`](crate::Session::child)).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lineage: Option<Lineage>,
    },
    /// A message of the conversation.
    Message {
        /// The message.
        message: Message,
    },
    /// A model call: its model, usage and timing, recorded after its reply. The context's size is
    /// measured from the latest one on the branch.
    ModelCall {
        /// The call.
        #[serde(flatten)]
        call: crate::types::ModelCall,
    },
    /// `null` removes the key.
    State {
        /// The state key.
        key: String,
        /// Its new value.
        value: Value,
    },
    /// Messages before `first_kept` leave the context, replaced by `summary`.
    Compaction {
        /// The summary of the messages it replaces, as the model reads it in their place.
        summary: String,
        /// The id of the first entry kept.
        first_kept: String,
        /// Estimated input tokens before compacting.
        tokens_before: u64,
        /// Anything else the compactor wants to keep with the summary.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<Value>,
    },
    /// Data of an app, extension or hook. Part of the tree, never part of the context.
    Custom {
        /// What the data is, chosen by whoever writes it.
        kind: String,
        /// The data.
        data: Value,
    },
    /// The entry the next one follows from now on, as [`Session::branch`](crate::Session::branch)
    /// chose it; `None` starts a new root. Entries after it follow on from there, so a session
    /// opens where its last tree entry or its last `Branch` left it, whichever came later.
    Branch {
        /// The entry chosen; `None` for an empty context.
        leaf: Option<String>,
    },
    /// A human-readable session name.
    Label {
        /// The name.
        name: String,
    },
    /// Model or reasoning chosen for the session from now on. `None` fields are unchanged.
    ModelChange {
        /// The model now used; `None` leaves it unchanged.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// The reasoning effort now used: `None` leaves it unchanged, and `Some(None)` sends none,
        /// so the model reasons at its default. Stored as absent and `null`.
        #[serde(
            default,
            deserialize_with = "some_effort",
            skip_serializing_if = "Option::is_none"
        )]
        reasoning: Option<Option<crate::types::Effort>>,
    },
}

/// A `reasoning` that is there, `null` included: a choice of the model's default.
fn some_effort<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<crate::types::Effort>>, D::Error> {
    Option::<crate::types::Effort>::deserialize(d).map(Some)
}

impl Record {
    /// Session settings (labels, model changes, the branch chosen) stay outside the tree and
    /// apply wherever they sit in the log.
    pub fn is_meta(&self) -> bool {
        matches!(
            self,
            Record::Label { .. } | Record::ModelChange { .. } | Record::Branch { .. }
        )
    }
}

/// Where a session that another one started comes from, kept in its header.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Lineage {
    /// The session that started it.
    pub parent: SessionId,
    /// The top-level session it descends from: its parent's root, or its parent when that was
    /// started by no other session.
    pub root: SessionId,
    /// How many sessions it is below its root: 1 for a child of a top-level session.
    pub depth: u32,
    /// What in the parent started it.
    pub origin: Origin,
    /// The parent's turn it was started in, if one was running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
}

/// What started a child session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "from", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Origin {
    /// A tool call ([`ToolCx::child`](crate::ToolCx::child)).
    Tool {
        /// The call's id.
        call: String,
    },
    /// A hook ([`HookCx::child`](crate::HookCx::child)).
    Hook,
    /// The app ([`Session::child`](crate::Session::child)).
    App,
}

/// The lineage in a session's header: `None` for a session no other session started.
pub fn lineage(entries: &[Entry]) -> Option<&Lineage> {
    match &entries.first()?.record {
        Record::Header { lineage, .. } => lineage.as_ref(),
        _ => None,
    }
}

/// What a store lists about a session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SessionMeta {
    /// The session's id.
    pub id: SessionId,
    /// The agent named in its header, if it has one.
    pub agent: Option<String>,
    /// Milliseconds since the Unix epoch.
    pub updated: u64,
    /// Its name, from the last [`Record::Label`] ([`Session::set_label`](crate::Session::set_label)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The session that started it, from its header; `None` for a top-level session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage: Option<Lineage>,
}

/// A store failed. Keeps the error that caused it, when there is one, as its
/// [`source`](std::error::Error::source).
#[derive(Clone, Debug)]
pub struct StoreError {
    message: String,
    source: Option<Arc<dyn std::error::Error + Send + Sync>>,
    conflict: bool,
}

impl StoreError {
    /// A failure described by `message`, with no underlying error.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            source: None,
            conflict: false,
        }
    }

    /// The session is another's to write, such as another process's ([`Store::claim`]).
    pub fn conflict(message: impl Into<String>) -> Self {
        Self {
            conflict: true,
            ..Self::new(message)
        }
    }

    /// Whether the session is another's to write ([`conflict`](Self::conflict)).
    pub fn is_conflict(&self) -> bool {
        self.conflict
    }

    /// `message`, caused by `source`.
    pub fn with_source(
        message: impl Into<String>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            message: message.into(),
            source: Some(Arc::new(source)),
            conflict: false,
        }
    }

    /// What went wrong, without the `store:` prefix.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The kind of the I/O error behind this one, if it came from I/O.
    pub fn io_kind(&self) -> Option<std::io::ErrorKind> {
        let source = self.source.as_deref()?;
        source
            .downcast_ref::<std::io::Error>()
            .map(std::io::Error::kind)
    }
}

/// Two store errors are equal when they say the same: the source is left out.
impl PartialEq for StoreError {
    fn eq(&self, other: &Self) -> bool {
        self.message == other.message && self.conflict == other.conflict
    }
}

/// A store error goes out as its message and whether it is a conflict; the source stays.
impl Serialize for StoreError {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut st = s.serialize_struct("StoreError", 2)?;
        st.serialize_field("message", &self.message)?;
        st.serialize_field("conflict", &self.conflict)?;
        st.end()
    }
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "store: {}", self.message)
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_deref()
            .map(|e| e as &(dyn std::error::Error + 'static))
    }
}

impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        Self::with_source(e.to_string(), e)
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(e: serde_json::Error) -> Self {
        Self::with_source(e.to_string(), e)
    }
}

/// Where sessions are kept, as append-only lists of entries.
///
/// It takes every [path-safe](SessionId::is_path_safe) id, and may refuse others with an
/// error. `StoreChecks`, in the `manifatura-testing` crate, checks that an implementation keeps
/// what these docs promise.
#[async_trait]
pub trait Store: Send + Sync {
    /// Appends in order. Implementations choose their own flushing; nothing in the framework
    /// asks for `fsync`.
    ///
    /// After an error, part of the batch may be stored: a store need not undo it, but what
    /// [`load`](Self::load) returns must stay readable. The session reads the store again before
    /// its next job, and goes on from the last entry of the batch the store kept.
    async fn append(&self, session: &SessionId, entries: &[Entry]) -> Result<(), StoreError>;
    /// Every entry of a session, in the order appended; empty for a session never written.
    async fn load(&self, session: &SessionId) -> Result<Vec<Entry>, StoreError>;
    /// Every session in the store.
    async fn list(&self) -> Result<Vec<SessionMeta>, StoreError>;
    /// Removes a session and everything kept with it; `false` when there was none. Stores that
    /// keep sessions for good leave this as it is, which refuses.
    async fn delete(&self, session: &SessionId) -> Result<bool, StoreError> {
        Err(StoreError::new(format!(
            "this store cannot delete sessions ({session})"
        )))
    }

    /// Claims `session` for writing: as a [`Session`](crate::Session) the store has is first
    /// read, or as a new one is first written. A store that others share (a directory two
    /// processes use) refuses a session another holds with a [`StoreError::conflict`]. Claims
    /// through this store are counted, not refused: each is undone by one
    /// [`release`](Self::release), and runtimes sharing the store keep to one writer per
    /// session themselves. The default claims nothing.
    async fn claim(&self, session: &SessionId) -> Result<(), StoreError> {
        let _ = session;
        Ok(())
    }

    /// Undoes a [`claim`](Self::claim), when the session that made it closes. The default does
    /// nothing.
    async fn release(&self, session: &SessionId) {
        let _ = session;
    }
}

#[async_trait]
impl<S: Store + ?Sized> Store for Arc<S> {
    async fn append(&self, session: &SessionId, entries: &[Entry]) -> Result<(), StoreError> {
        (**self).append(session, entries).await
    }
    async fn load(&self, session: &SessionId) -> Result<Vec<Entry>, StoreError> {
        (**self).load(session).await
    }
    async fn list(&self) -> Result<Vec<SessionMeta>, StoreError> {
        (**self).list().await
    }
    async fn delete(&self, session: &SessionId) -> Result<bool, StoreError> {
        (**self).delete(session).await
    }
    async fn claim(&self, session: &SessionId) -> Result<(), StoreError> {
        (**self).claim(session).await
    }
    async fn release(&self, session: &SessionId) {
        (**self).release(session).await
    }
}

/// Keeps sessions in process memory. The default store; also for tests and evals.
#[derive(Default)]
pub struct MemoryStore {
    sessions: Mutex<HashMap<SessionId, Vec<Entry>>>,
}

impl std::fmt::Debug for MemoryStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let sessions = self.sessions.lock().unwrap().len();
        f.debug_struct("MemoryStore")
            .field("sessions", &sessions)
            .finish()
    }
}

impl MemoryStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Store for MemoryStore {
    async fn append(&self, session: &SessionId, entries: &[Entry]) -> Result<(), StoreError> {
        let mut map = self.sessions.lock().unwrap();
        map.entry(session.clone())
            .or_default()
            .extend_from_slice(entries);
        Ok(())
    }

    async fn load(&self, session: &SessionId) -> Result<Vec<Entry>, StoreError> {
        Ok(self
            .sessions
            .lock()
            .unwrap()
            .get(session)
            .cloned()
            .unwrap_or_default())
    }

    async fn delete(&self, session: &SessionId) -> Result<bool, StoreError> {
        Ok(self.sessions.lock().unwrap().remove(session).is_some())
    }

    async fn list(&self) -> Result<Vec<SessionMeta>, StoreError> {
        let map = self.sessions.lock().unwrap();
        let mut out: Vec<SessionMeta> = map
            .iter()
            .map(|(id, log)| session_meta(id.clone(), log))
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }
}

impl SessionMeta {
    /// What is known of session `id` with nothing read yet: no agent, no label, updated at 0.
    /// Stores fill it in from the session, or use [`session_meta`].
    pub fn new(id: SessionId) -> Self {
        Self {
            id,
            agent: None,
            updated: 0,
            label: None,
            lineage: None,
        }
    }
}

/// Builds [`SessionMeta`] from a session's entries: the agent from its header, the time of its
/// last entry, and its last label. Given only the header, the label is left out.
pub fn session_meta(id: SessionId, log: &[Entry]) -> SessionMeta {
    let agent = match log.first().map(|e| &e.record) {
        Some(Record::Header { agent, .. }) => Some(agent.clone()),
        _ => None,
    };
    let label = log.iter().rev().find_map(|e| match &e.record {
        Record::Label { name } => Some(name.clone()),
        _ => None,
    });
    SessionMeta {
        id,
        agent,
        updated: log.last().map(|e| e.ts).unwrap_or(0),
        label,
        lineage: lineage(log).cloned(),
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 16 hex characters, unique enough for entry and turn ids.
pub fn new_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    h.write_u128(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    format!("{:016x}", h.finish())
}
