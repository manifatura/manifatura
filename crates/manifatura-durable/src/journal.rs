use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use manifatura_core::{SessionId, ToolResult, new_id};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

mod tool_result_serde {
    use super::*;

    #[derive(Serialize, Deserialize)]
    struct Wire {
        output: String,
        #[serde(default)]
        is_error: bool,
        #[serde(default)]
        terminate: bool,
    }

    pub fn serialize<S: Serializer>(r: &ToolResult, s: S) -> Result<S::Ok, S::Error> {
        Wire {
            output: r.output.clone(),
            is_error: r.is_error,
            terminate: r.terminate,
        }
        .serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<ToolResult, D::Error> {
        let w = Wire::deserialize(d)?;
        Ok(ToolResult {
            output: w.output,
            is_error: w.is_error,
            terminate: w.terminate,
        })
    }
}

/// Errors returned by a [`Journal`] backend.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum JournalError {
    /// Underlying storage or filesystem failure.
    Io(String),
    /// A requested wait token or record was not found (or was already answered).
    NotFound(String),
    /// Stored journal data could not be decoded.
    Corrupt(String),
    /// A session id or key is not valid for this backend (for example, not path-safe).
    InvalidKey(String),
}

impl fmt::Display for JournalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(m) => write!(f, "journal I/O error: {m}"),
            Self::NotFound(m) => write!(f, "journal record not found: {m}"),
            Self::Corrupt(m) => write!(f, "corrupt journal data: {m}"),
            Self::InvalidKey(m) => write!(f, "invalid journal key: {m}"),
        }
    }
}

impl std::error::Error for JournalError {}

/// Identifies one tool-call batch within a session's current branch.
///
/// Including `last_branch` makes stale checkpoints unreachable automatically after
/// [`Session::branch`](manifatura_core::Session::branch), without requiring any hook on branching.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct BatchKey {
    /// The session owning this batch.
    pub session: SessionId,
    /// The assistant message entry id that emitted the tool calls
    /// ([`HookCx::last_message_entry`](manifatura_core::HookCx::last_message_entry)).
    pub message_entry: String,
    /// The session's latest `Record::Branch` entry id when this batch started
    /// ([`HookCx::last_branch`](manifatura_core::HookCx::last_branch)).
    pub last_branch: Option<String>,
}

impl BatchKey {
    /// Creates a new batch key.
    pub fn new(
        session: SessionId,
        message_entry: impl Into<String>,
        last_branch: Option<String>,
    ) -> Self {
        Self {
            session,
            message_entry: message_entry.into(),
            last_branch,
        }
    }
}

/// The resolution supplied for a pending [`PendingWait`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
#[non_exhaustive]
pub enum WaitDecision {
    /// Allow the suspended tool call to execute on resume.
    Allow,
    /// Deny the suspended tool call with `reason` on resume.
    Deny {
        /// Why the call was denied.
        reason: String,
    },
    /// Supply a tool result directly on resume without executing the tool.
    Result {
        /// The result the model should read.
        #[serde(with = "tool_result_serde")]
        result: ToolResult,
    },
}

/// The journaled lifecycle state of one tool call inside a [`BatchKey`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum CallRecord {
    /// Persisted write-ahead *before* the tool began executing.
    Started,
    /// Persisted immediately when the tool finished executing.
    Completed {
        /// The tool's output.
        #[serde(with = "tool_result_serde")]
        result: ToolResult,
        /// Session state writes recorded via `ToolCx::set_state` / `clear_state`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        state_writes: Vec<(String, Value)>,
        /// Custom records recorded via `ToolCx::custom`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        custom: Vec<(String, Value)>,
    },
    /// Persisted when a gate or approval denied the call.
    Denied {
        /// Why the call was denied.
        reason: String,
    },
    /// Persisted before suspending the turn to wait on an external/human decision.
    Waiting {
        /// Unique token identifying this pending wait across processes.
        token: String,
        /// Gate kind (for example, `"approval"` or `"durable.interrupted"`).
        kind: String,
        /// Caller-defined payload describing what is waiting.
        data: Value,
    },
    /// Persisted when [`Journal::answer_wait`] resolved a pending wait.
    Answered {
        /// The token that was answered.
        token: String,
        /// How the wait was resolved.
        decision: WaitDecision,
    },
}

/// Summary of a tool call currently suspended waiting for an answer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PendingWait {
    /// Unique wait token to pass to [`Journal::answer_wait`].
    pub token: String,
    /// The session that is suspended.
    pub session: SessionId,
    /// The assistant message entry id owning the suspended batch.
    pub message_entry: String,
    /// The branch watermark when the batch started.
    pub last_branch: Option<String>,
    /// The tool call id waiting for a decision.
    pub call_id: String,
    /// The tool name being called.
    pub tool: String,
    /// The suspension kind.
    pub kind: String,
    /// The suspension payload.
    pub data: Value,
}

/// Operational write-ahead checkpoint store and pending-wait index for durable execution.
///
/// Unlike [`manifatura_core::Store`] (an append-only conversation history log), a `Journal` stores
/// ephemeral in-flight execution state:
/// - Implementations should commit durably (e.g. `fsync` or database transaction) before returning
///   `Ok(())` from [`record_call`](Self::record_call) and [`answer_wait`](Self::answer_wait).
/// - Completed batches are garbage-collected via [`clear_batch`](Self::clear_batch) once the
///   session's `Role::Tool` message is committed to `Store`.
#[async_trait]
pub trait Journal: Send + Sync {
    /// Loads all recorded call states for `key`. Returns an empty map when none exist.
    async fn load_batch(
        &self,
        key: &BatchKey,
    ) -> Result<BTreeMap<String, CallRecord>, JournalError>;

    /// Persists the state of `call_id` (for `tool`) within `key`.
    async fn record_call(
        &self,
        key: &BatchKey,
        call_id: &str,
        tool: &str,
        record: CallRecord,
    ) -> Result<(), JournalError>;

    /// Transitions the pending wait identified by `token` to [`CallRecord::Answered`] and returns
    /// its [`PendingWait`] metadata (including which session to resume).
    ///
    /// Returns [`JournalError::NotFound`] if `token` does not exist or was already answered.
    async fn answer_wait(
        &self,
        token: &str,
        decision: WaitDecision,
    ) -> Result<PendingWait, JournalError>;

    /// Looks up a currently pending wait by `token`.
    async fn find_wait(&self, token: &str) -> Result<Option<PendingWait>, JournalError>;

    /// Lists all currently pending waits, optionally filtered to one `session`.
    async fn list_waiting(
        &self,
        session: Option<&SessionId>,
    ) -> Result<Vec<PendingWait>, JournalError>;

    /// Removes all checkpoints and waits for `key` after its `Role::Tool` message has committed.
    async fn clear_batch(&self, key: &BatchKey) -> Result<(), JournalError>;

    /// Removes all journal state for `session`.
    async fn clear_session(&self, session: &SessionId) -> Result<(), JournalError>;
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredCall {
    tool: String,
    record: CallRecord,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct SessionJournalData {
    /// Keyed by `(message_entry, last_branch)` encoded as a flat list for JSON compatibility.
    batches: Vec<StoredBatch>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredBatch {
    message_entry: String,
    last_branch: Option<String>,
    calls: BTreeMap<String, StoredCall>,
}

impl SessionJournalData {
    fn batch(&self, key: &BatchKey) -> Option<&StoredBatch> {
        self.batches
            .iter()
            .find(|b| b.message_entry == key.message_entry && b.last_branch == key.last_branch)
    }

    fn batch_mut(&mut self, key: &BatchKey) -> &mut StoredBatch {
        if let Some(pos) = self
            .batches
            .iter()
            .position(|b| b.message_entry == key.message_entry && b.last_branch == key.last_branch)
        {
            return &mut self.batches[pos];
        }
        self.batches.push(StoredBatch {
            message_entry: key.message_entry.clone(),
            last_branch: key.last_branch.clone(),
            calls: BTreeMap::new(),
        });
        self.batches.last_mut().expect("just pushed")
    }

    fn clear_batch(&mut self, key: &BatchKey) {
        self.batches.retain(|b| {
            !(b.message_entry == key.message_entry && b.last_branch == key.last_branch)
        });
    }

    fn pending_waits(&self, session: &SessionId) -> Vec<PendingWait> {
        let mut out = Vec::new();
        for batch in &self.batches {
            for (call_id, entry) in &batch.calls {
                if let CallRecord::Waiting { token, kind, data } = &entry.record {
                    out.push(PendingWait {
                        token: token.clone(),
                        session: session.clone(),
                        message_entry: batch.message_entry.clone(),
                        last_branch: batch.last_branch.clone(),
                        call_id: call_id.clone(),
                        tool: entry.tool.clone(),
                        kind: kind.clone(),
                        data: data.clone(),
                    });
                }
            }
        }
        out
    }

    fn answer_wait(
        &mut self,
        session: &SessionId,
        token: &str,
        decision: &WaitDecision,
    ) -> Option<PendingWait> {
        for batch in &mut self.batches {
            for (call_id, entry) in &mut batch.calls {
                if let CallRecord::Waiting {
                    token: existing,
                    kind,
                    data,
                } = &entry.record
                    && existing == token
                {
                    let wait = PendingWait {
                        token: existing.clone(),
                        session: session.clone(),
                        message_entry: batch.message_entry.clone(),
                        last_branch: batch.last_branch.clone(),
                        call_id: call_id.clone(),
                        tool: entry.tool.clone(),
                        kind: kind.clone(),
                        data: data.clone(),
                    };
                    entry.record = CallRecord::Answered {
                        token: existing.clone(),
                        decision: decision.clone(),
                    };
                    return Some(wait);
                }
            }
        }
        None
    }
}

/// In-memory [`Journal`] for tests and single-process applications.
#[derive(Clone, Debug, Default)]
pub struct MemoryJournal {
    sessions: Arc<Mutex<HashMap<SessionId, SessionJournalData>>>,
}

impl MemoryJournal {
    /// Creates an empty in-memory journal.
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Journal for MemoryJournal {
    async fn load_batch(
        &self,
        key: &BatchKey,
    ) -> Result<BTreeMap<String, CallRecord>, JournalError> {
        let guard = self.sessions.lock().unwrap();
        let Some(data) = guard.get(&key.session) else {
            return Ok(BTreeMap::new());
        };
        let Some(batch) = data.batch(key) else {
            return Ok(BTreeMap::new());
        };
        Ok(batch
            .calls
            .iter()
            .map(|(k, v)| (k.clone(), v.record.clone()))
            .collect())
    }

    async fn record_call(
        &self,
        key: &BatchKey,
        call_id: &str,
        tool: &str,
        record: CallRecord,
    ) -> Result<(), JournalError> {
        let mut guard = self.sessions.lock().unwrap();
        let session = guard.entry(key.session.clone()).or_default();
        let batch = session.batch_mut(key);
        batch.calls.insert(
            call_id.to_string(),
            StoredCall {
                tool: tool.to_string(),
                record,
            },
        );
        Ok(())
    }

    async fn answer_wait(
        &self,
        token: &str,
        decision: WaitDecision,
    ) -> Result<PendingWait, JournalError> {
        let mut guard = self.sessions.lock().unwrap();
        for (session_id, data) in guard.iter_mut() {
            if let Some(wait) = data.answer_wait(session_id, token, &decision) {
                return Ok(wait);
            }
        }
        Err(JournalError::NotFound(format!(
            "no pending wait for token `{token}`"
        )))
    }

    async fn find_wait(&self, token: &str) -> Result<Option<PendingWait>, JournalError> {
        let guard = self.sessions.lock().unwrap();
        for (session_id, data) in guard.iter() {
            if let Some(wait) = data
                .pending_waits(session_id)
                .into_iter()
                .find(|w| w.token == token)
            {
                return Ok(Some(wait));
            }
        }
        Ok(None)
    }

    async fn list_waiting(
        &self,
        session: Option<&SessionId>,
    ) -> Result<Vec<PendingWait>, JournalError> {
        let guard = self.sessions.lock().unwrap();
        let mut waits = Vec::new();
        match session {
            Some(id) => {
                if let Some(data) = guard.get(id) {
                    waits.extend(data.pending_waits(id));
                }
            }
            None => {
                for (id, data) in guard.iter() {
                    waits.extend(data.pending_waits(id));
                }
            }
        }
        waits.sort_by(|a, b| a.token.cmp(&b.token));
        Ok(waits)
    }

    async fn clear_batch(&self, key: &BatchKey) -> Result<(), JournalError> {
        let mut guard = self.sessions.lock().unwrap();
        if let Some(data) = guard.get_mut(&key.session) {
            data.clear_batch(key);
            if data.batches.is_empty() {
                guard.remove(&key.session);
            }
        }
        Ok(())
    }

    async fn clear_session(&self, session: &SessionId) -> Result<(), JournalError> {
        self.sessions.lock().unwrap().remove(session);
        Ok(())
    }
}

/// File-backed [`Journal`] using atomic temp-file writes and `sync_all()` (`fsync`).
///
/// Each active or suspended session gets one `<session_id>.journal.json` file in `dir`. Completed
/// batches are deleted automatically by [`Journal::clear_batch`], keeping the directory small.
/// Session ids must satisfy [`SessionId::is_path_safe`].
#[derive(Clone, Debug)]
pub struct FileJournal {
    dir: PathBuf,
    /// Serializes writes within one process so concurrent tool completions never race on the same
    /// session file.
    lock: Arc<tokio::sync::Mutex<()>>,
}

const SUFFIX: &str = ".journal.json";

impl FileJournal {
    /// Opens (or creates) a file-backed journal in `dir`.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, JournalError> {
        let dir = dir.into();
        fs::create_dir_all(&dir).map_err(|e| JournalError::Io(e.to_string()))?;
        Ok(Self {
            dir,
            lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    /// The directory holding active journal files.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path_for(dir: &Path, session: &SessionId) -> Result<PathBuf, JournalError> {
        if !session.is_path_safe() {
            return Err(JournalError::InvalidKey(format!(
                "session id `{}` is not path-safe",
                session.as_str()
            )));
        }
        Ok(dir.join(format!("{}{SUFFIX}", session.as_str())))
    }

    fn read_file(path: &Path) -> Result<Option<SessionJournalData>, JournalError> {
        match fs::read(path) {
            Ok(bytes) => {
                let data: SessionJournalData = serde_json::from_slice(&bytes)
                    .map_err(|e| JournalError::Corrupt(format!("{}: {e}", path.display())))?;
                Ok(Some(data))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(JournalError::Io(e.to_string())),
        }
    }

    fn write_file_atomic(
        dir: &Path,
        path: &Path,
        data: &SessionJournalData,
    ) -> Result<(), JournalError> {
        if data.batches.is_empty() {
            match fs::remove_file(path) {
                Ok(()) => {
                    sync_dir(dir);
                    return Ok(());
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(JournalError::Io(e.to_string())),
            }
        }
        let bytes = serde_json::to_vec(data).map_err(|e| JournalError::Io(e.to_string()))?;
        let tmp = dir.join(format!(".tmp-{}.journal", new_id()));
        {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .map_err(|e| JournalError::Io(e.to_string()))?;
            f.write_all(&bytes)
                .map_err(|e| JournalError::Io(e.to_string()))?;
            f.sync_all().map_err(|e| JournalError::Io(e.to_string()))?;
        }
        if let Err(e) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(JournalError::Io(e.to_string()));
        }
        sync_dir(dir);
        Ok(())
    }

    fn list_session_files(dir: &Path) -> Result<Vec<(SessionId, PathBuf)>, JournalError> {
        let mut out = Vec::new();
        let entries = match fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(JournalError::Io(e.to_string())),
        };
        for entry in entries {
            let entry = entry.map_err(|e| JournalError::Io(e.to_string()))?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(stem) = name.strip_suffix(SUFFIX) else {
                continue;
            };
            if stem.starts_with('.') {
                continue;
            }
            out.push((SessionId::from(stem), entry.path()));
        }
        Ok(out)
    }
}

fn sync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

#[async_trait]
impl Journal for FileJournal {
    async fn load_batch(
        &self,
        key: &BatchKey,
    ) -> Result<BTreeMap<String, CallRecord>, JournalError> {
        let _guard = self.lock.lock().await;
        let dir = self.dir.clone();
        let key = key.clone();
        tokio::task::spawn_blocking(move || {
            let path = Self::path_for(&dir, &key.session)?;
            let Some(data) = Self::read_file(&path)? else {
                return Ok(BTreeMap::new());
            };
            let Some(batch) = data.batch(&key) else {
                return Ok(BTreeMap::new());
            };
            Ok(batch
                .calls
                .iter()
                .map(|(k, v)| (k.clone(), v.record.clone()))
                .collect())
        })
        .await
        .map_err(|e| JournalError::Io(e.to_string()))?
    }

    async fn record_call(
        &self,
        key: &BatchKey,
        call_id: &str,
        tool: &str,
        record: CallRecord,
    ) -> Result<(), JournalError> {
        let _guard = self.lock.lock().await;
        let dir = self.dir.clone();
        let key = key.clone();
        let call_id = call_id.to_string();
        let tool = tool.to_string();
        tokio::task::spawn_blocking(move || {
            let path = Self::path_for(&dir, &key.session)?;
            let mut data = Self::read_file(&path)?.unwrap_or_default();
            let batch = data.batch_mut(&key);
            batch.calls.insert(call_id, StoredCall { tool, record });
            Self::write_file_atomic(&dir, &path, &data)
        })
        .await
        .map_err(|e| JournalError::Io(e.to_string()))?
    }

    async fn answer_wait(
        &self,
        token: &str,
        decision: WaitDecision,
    ) -> Result<PendingWait, JournalError> {
        let _guard = self.lock.lock().await;
        let dir = self.dir.clone();
        let token = token.to_string();
        tokio::task::spawn_blocking(move || {
            for (session_id, path) in Self::list_session_files(&dir)? {
                let Some(mut data) = Self::read_file(&path)? else {
                    continue;
                };
                if let Some(wait) = data.answer_wait(&session_id, &token, &decision) {
                    Self::write_file_atomic(&dir, &path, &data)?;
                    return Ok(wait);
                }
            }
            Err(JournalError::NotFound(format!(
                "no pending wait for token `{token}`"
            )))
        })
        .await
        .map_err(|e| JournalError::Io(e.to_string()))?
    }

    async fn find_wait(&self, token: &str) -> Result<Option<PendingWait>, JournalError> {
        let _guard = self.lock.lock().await;
        let dir = self.dir.clone();
        let token = token.to_string();
        tokio::task::spawn_blocking(move || {
            for (session_id, path) in Self::list_session_files(&dir)? {
                let Some(data) = Self::read_file(&path)? else {
                    continue;
                };
                if let Some(wait) = data
                    .pending_waits(&session_id)
                    .into_iter()
                    .find(|w| w.token == token)
                {
                    return Ok(Some(wait));
                }
            }
            Ok(None)
        })
        .await
        .map_err(|e| JournalError::Io(e.to_string()))?
    }

    async fn list_waiting(
        &self,
        session: Option<&SessionId>,
    ) -> Result<Vec<PendingWait>, JournalError> {
        let _guard = self.lock.lock().await;
        let dir = self.dir.clone();
        let session = session.cloned();
        tokio::task::spawn_blocking(move || {
            let mut waits = Vec::new();
            match session {
                Some(id) => {
                    let path = Self::path_for(&dir, &id)?;
                    if let Some(data) = Self::read_file(&path)? {
                        waits.extend(data.pending_waits(&id));
                    }
                }
                None => {
                    for (id, path) in Self::list_session_files(&dir)? {
                        if let Some(data) = Self::read_file(&path)? {
                            waits.extend(data.pending_waits(&id));
                        }
                    }
                }
            }
            waits.sort_by(|a, b| a.token.cmp(&b.token));
            Ok(waits)
        })
        .await
        .map_err(|e| JournalError::Io(e.to_string()))?
    }

    async fn clear_batch(&self, key: &BatchKey) -> Result<(), JournalError> {
        let _guard = self.lock.lock().await;
        let dir = self.dir.clone();
        let key = key.clone();
        tokio::task::spawn_blocking(move || {
            let path = Self::path_for(&dir, &key.session)?;
            let Some(mut data) = Self::read_file(&path)? else {
                return Ok(());
            };
            data.clear_batch(&key);
            Self::write_file_atomic(&dir, &path, &data)
        })
        .await
        .map_err(|e| JournalError::Io(e.to_string()))?
    }

    async fn clear_session(&self, session: &SessionId) -> Result<(), JournalError> {
        let _guard = self.lock.lock().await;
        let dir = self.dir.clone();
        let session = session.clone();
        tokio::task::spawn_blocking(move || {
            let path = Self::path_for(&dir, &session)?;
            match fs::remove_file(&path) {
                Ok(()) => {
                    sync_dir(&dir);
                    Ok(())
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(JournalError::Io(e.to_string())),
            }
        })
        .await
        .map_err(|e| JournalError::Io(e.to_string()))?
    }
}
