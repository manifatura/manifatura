use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use manifatura_actions::{Answer, Question};
use manifatura_core::{Media, SessionId, ToolCall, ToolFailure, ToolResult, new_id};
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
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        media: Vec<Media>,
    }

    pub fn serialize<S: Serializer>(r: &ToolResult, s: S) -> Result<S::Ok, S::Error> {
        Wire {
            output: r.output.clone(),
            is_error: r.is_error,
            terminate: r.terminate,
            media: r.media.clone(),
        }
        .serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<ToolResult, D::Error> {
        let w = Wire::deserialize(d)?;
        let mut r = ToolResult::ok(w.output);
        r.is_error = w.is_error;
        r.terminate = w.terminate;
        r.media = w.media;
        Ok(r)
    }
}

/// Errors returned by a [`Storage`] backend.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum StorageError {
    /// Underlying storage or filesystem failure.
    Io(String),
    /// A requested wait token or record was not found (or was already answered).
    NotFound(String),
    /// Stored data could not be decoded, or is in a format this version doesn't read.
    Corrupt(String),
    /// A session id or key is not valid for this backend (for example, not path-safe).
    InvalidKey(String),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(m) => write!(f, "durable storage I/O error: {m}"),
            Self::NotFound(m) => write!(f, "durable record not found: {m}"),
            Self::Corrupt(m) => write!(f, "corrupt durable data: {m}"),
            Self::InvalidKey(m) => write!(f, "invalid durable key: {m}"),
        }
    }
}

impl std::error::Error for StorageError {}

/// One batch of tool calls: the session, and the entry of the assistant message that made
/// them ([`ToolCx::message_entry`](manifatura_core::ToolCx::message_entry)).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct BatchKey {
    /// The session owning this batch.
    pub session: SessionId,
    /// The assistant message entry id that made the calls.
    pub message_entry: String,
}

impl BatchKey {
    /// The batch of `message_entry` in `session`.
    pub fn new(session: SessionId, message_entry: impl Into<String>) -> Self {
        Self {
            session,
            message_entry: message_entry.into(),
        }
    }
}

/// The answer to a pending [`PendingWait`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
#[non_exhaustive]
pub enum WaitDecision {
    /// Let the call run on resume.
    Allow,
    /// Let it run, and later calls in the same scope for the rest of the session.
    AllowAlways {
        /// The scope agreed to, as the wait's `data` showed it (`scope`). A rule that asks
        /// about another by the time the session resumes takes this for [`Self::Allow`].
        scope: String,
    },
    /// Let it run, and keep the grants the wait offered beyond the session.
    AllowAndRemember {
        /// The scope the wait's `data` showed, which holds for the session where no grant was
        /// offered.
        scope: String,
        /// The grants agreed to, as the wait's `data` showed them (`grants`). A rule that
        /// offers others by the time the session resumes takes this for [`Self::Allow`].
        grants: Vec<String>,
        /// Which of the `places` it showed to keep them in; the first when `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        place: Option<String>,
    },
    /// Refuse the call with `reason` on resume.
    Deny {
        /// Why the call was refused.
        reason: String,
    },
    /// Answer the call with `result` on resume, without running the tool.
    Result {
        /// The result the model should read.
        #[serde(with = "tool_result_serde")]
        result: ToolResult,
    },
}

impl WaitDecision {
    /// Whether the call may run.
    pub fn allows(&self) -> bool {
        !matches!(self, Self::Deny { .. } | Self::Result { .. })
    }

    /// What it answers to `question`, which may have changed since it was given: never more
    /// than was agreed to.
    pub(crate) fn answer(&self, question: &Question) -> Answer {
        let r = &question.request;
        match self {
            Self::AllowAlways { scope } if *scope == r.scope => Answer::AllowAlways,
            Self::AllowAndRemember {
                scope,
                grants,
                place,
            } if *scope == r.scope && *grants == r.grants => match place {
                Some(place) => Answer::AllowAndRememberIn(place.clone()),
                None => Answer::AllowAndRemember,
            },
            Self::Deny { reason } => Answer::Deny(Some(reason.clone())),
            _ => Answer::Allow,
        }
    }
}

/// Where one tool call of a [`BatchKey`] stands.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum CallRecord {
    /// Written before the tool started.
    Started,
    /// The tool finished with a result.
    Completed {
        /// The tool's output.
        #[serde(with = "tool_result_serde")]
        result: ToolResult,
        /// Session state writes the call made, in order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        state_writes: Vec<(String, Value)>,
        /// Custom records the call made, in order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        custom: Vec<(String, Value)>,
    },
    /// The call ended without a result of its tool's own.
    Failed {
        /// Why.
        failure: ToolFailure,
    },
    /// Waiting for an answer from outside, such as a person: written before the turn
    /// suspends.
    Waiting {
        /// Identifies the wait across processes.
        token: String,
        /// What it waits for (for example, `"approval"` or `"interrupted"`).
        kind: String,
        /// What the waiting code says about it.
        data: Value,
    },
    /// A wait that [`Storage::answer_wait`] answered.
    Answered {
        /// The token that was answered.
        token: String,
        /// The answer.
        decision: WaitDecision,
    },
}

/// A question about a call as a person saw it, which tells what an answer covers: a rule that
/// asks another one later has not been answered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ShownQuestion {
    /// Which approval it is.
    pub kind: String,
    /// What "always" would have covered.
    pub scope: String,
    /// Why it was asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl From<&Question> for ShownQuestion {
    fn from(q: &Question) -> Self {
        Self {
            kind: q.kind.clone(),
            scope: q.request.scope.clone(),
            reason: q.request.reason.clone(),
        }
    }
}

/// A call as stored: the tool and input it was recorded for, so a different call under the same
/// id is never taken for it, its [`CallRecord`], the code that recorded it, and how many times
/// it started.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CallEntry {
    /// The tool's name.
    pub tool: String,
    /// The call's input.
    pub input: Value,
    /// Where it stands.
    pub record: CallRecord,
    /// The app's identity for the code that recorded it, as given to
    /// [`Durable::new`](crate::Durable::new); `None` when it gave none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// How many times it started, across processes.
    #[serde(default)]
    pub starts: u32,
    /// The kinds of approval its rules asked for since it last started, the one waited for
    /// last. Empty for a wait `on_resume` asked for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub asked: Vec<String>,
    /// The answers to all of `asked` but the last, in its order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<WaitDecision>,
    /// The questions behind `asked`, in its order. Fewer than `asked` in data kept by a version
    /// without them, whose answers then hold for nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shown: Vec<ShownQuestion>,
    /// What it was approved for when it last started.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approved: Vec<ShownQuestion>,
}

impl CallEntry {
    /// `call` standing at `record`, recorded by `code`, started `starts` times.
    pub fn new(call: &ToolCall, record: CallRecord, code: Option<String>, starts: u32) -> Self {
        Self {
            tool: call.name.clone(),
            input: call.input.clone(),
            record,
            code,
            starts,
            asked: Vec::new(),
            answers: Vec::new(),
            shown: Vec::new(),
            approved: Vec::new(),
        }
    }

    /// The questions allowed since the call last started, each with its answer. For a wait
    /// `on_resume` asked for, what the call was approved for when it started: allowing it to run
    /// again covers those, and nothing asked since.
    pub(crate) fn allowed(&self) -> Vec<(ShownQuestion, WaitDecision)> {
        let CallRecord::Answered { decision, .. } = &self.record else {
            return Vec::new();
        };
        if !decision.allows() {
            return Vec::new();
        }
        if self.asked.is_empty() {
            let approved = self.approved.iter().cloned();
            return approved.map(|q| (q, WaitDecision::Allow)).collect();
        }
        if self.shown.len() != self.asked.len() {
            return Vec::new();
        }
        let answers = self.answers.iter().chain([decision]).cloned();
        self.shown.iter().cloned().zip(answers).collect()
    }

    /// The answer given to `question` since the call last started, if it was allowed.
    pub(crate) fn answer(&self, question: &Question) -> Option<Answer> {
        let asked = ShownQuestion::from(question);
        let mut allowed = self.allowed().into_iter();
        allowed
            .find(|(shown, _)| *shown == asked)
            .map(|(_, decision)| decision.answer(question))
    }

    /// Whether it was recorded for `call`: the same tool, and the same input as JSON values
    /// (the order of an object's keys doesn't matter).
    pub fn is_for(&self, call: &ToolCall) -> bool {
        self.tool == call.name && self.input == call.input
    }
}

/// A tool call suspended until someone answers it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PendingWait {
    /// The token to answer it by.
    pub token: String,
    /// The suspended session.
    pub session: SessionId,
    /// The assistant message entry id of its batch.
    pub message_entry: String,
    /// The waiting call's id.
    pub call_id: String,
    /// The tool it calls.
    pub tool: String,
    /// What it waits for.
    pub kind: String,
    /// What the waiting code says about it.
    pub data: Value,
}

/// Where [`Durable`](crate::Durable) keeps calls in flight and the waits on them, apart from
/// the conversation in [`Store`](manifatura_core::Store).
///
/// - A session keeps one batch: recording a call of another batch drops the session's previous
///   one, whose results the session has recorded by then.
/// - [`record_call`](Self::record_call) and [`answer_wait`](Self::answer_wait) are durable
///   (`fsync`, a committed transaction) before they return `Ok`.
///
/// `testing::StorageChecks` (feature `testing`) runs the contract against an implementation.
#[async_trait]
pub trait Storage: Send + Sync + 'static {
    /// The calls recorded for `key`; empty when there are none.
    async fn load_batch(&self, key: &BatchKey)
    -> Result<BTreeMap<String, CallEntry>, StorageError>;

    /// Keeps `entry` as call `call_id` of `key`, dropping the session's other batch if it has
    /// one.
    async fn record_call(
        &self,
        key: &BatchKey,
        call_id: &str,
        entry: CallEntry,
    ) -> Result<(), StorageError>;

    /// Answers the pending wait `token`, and gives it, with the session to resume. Only the
    /// call's [`record`](CallEntry::record) changes; the rest of its entry stays.
    /// [`StorageError::NotFound`] when no wait by that token is pending.
    async fn answer_wait(
        &self,
        token: &str,
        decision: WaitDecision,
    ) -> Result<PendingWait, StorageError>;

    /// The pending wait `token`, if there is one.
    async fn find_wait(&self, token: &str) -> Result<Option<PendingWait>, StorageError>;

    /// The pending waits, of one `session` or of all.
    async fn list_waiting(
        &self,
        session: Option<&SessionId>,
    ) -> Result<Vec<PendingWait>, StorageError>;

    /// Drops everything kept for `session`, such as when its batch is done and nothing will
    /// follow.
    async fn clear_session(&self, session: &SessionId) -> Result<(), StorageError>;
}

/// The version of the data kept per session; data of another version is not read.
const VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SessionData {
    version: u32,
    batch: StoredBatch,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredBatch {
    message_entry: String,
    calls: BTreeMap<String, CallEntry>,
}

impl SessionData {
    fn new(message_entry: &str) -> Self {
        Self {
            version: VERSION,
            batch: StoredBatch {
                message_entry: message_entry.to_string(),
                calls: BTreeMap::new(),
            },
        }
    }

    fn calls(&self, key: &BatchKey) -> BTreeMap<String, CallEntry> {
        if self.batch.message_entry == key.message_entry {
            self.batch.calls.clone()
        } else {
            BTreeMap::new()
        }
    }

    /// Keeps `entry` in `key`'s batch, starting it afresh when it is another.
    fn record(data: Option<Self>, key: &BatchKey, call_id: &str, entry: CallEntry) -> Self {
        let mut data = data
            .filter(|d| d.batch.message_entry == key.message_entry)
            .unwrap_or_else(|| Self::new(&key.message_entry));
        data.batch.calls.insert(call_id.to_string(), entry);
        data
    }

    fn pending_waits(&self, session: &SessionId) -> Vec<PendingWait> {
        let mut out = Vec::new();
        for (call_id, entry) in &self.batch.calls {
            if let CallRecord::Waiting { token, kind, data } = &entry.record {
                out.push(PendingWait {
                    token: token.clone(),
                    session: session.clone(),
                    message_entry: self.batch.message_entry.clone(),
                    call_id: call_id.clone(),
                    tool: entry.tool.clone(),
                    kind: kind.clone(),
                    data: data.clone(),
                });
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
        let wait = self
            .pending_waits(session)
            .into_iter()
            .find(|w| w.token == token)?;
        let entry = self.batch.calls.get_mut(&wait.call_id)?;
        entry.record = CallRecord::Answered {
            token: token.to_string(),
            decision: decision.clone(),
        };
        Some(wait)
    }
}

/// [`Storage`] in memory, for tests and for waits that need not outlive the process.
#[derive(Clone, Debug, Default)]
pub struct MemoryStorage {
    sessions: Arc<Mutex<HashMap<SessionId, SessionData>>>,
}

impl MemoryStorage {
    /// Empty storage.
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Storage for MemoryStorage {
    async fn load_batch(
        &self,
        key: &BatchKey,
    ) -> Result<BTreeMap<String, CallEntry>, StorageError> {
        let guard = self.sessions.lock().unwrap();
        Ok(guard
            .get(&key.session)
            .map(|d| d.calls(key))
            .unwrap_or_default())
    }

    async fn record_call(
        &self,
        key: &BatchKey,
        call_id: &str,
        entry: CallEntry,
    ) -> Result<(), StorageError> {
        let mut guard = self.sessions.lock().unwrap();
        let data = SessionData::record(guard.remove(&key.session), key, call_id, entry);
        guard.insert(key.session.clone(), data);
        Ok(())
    }

    async fn answer_wait(
        &self,
        token: &str,
        decision: WaitDecision,
    ) -> Result<PendingWait, StorageError> {
        let mut guard = self.sessions.lock().unwrap();
        for (session_id, data) in guard.iter_mut() {
            if let Some(wait) = data.answer_wait(session_id, token, &decision) {
                return Ok(wait);
            }
        }
        Err(StorageError::NotFound(format!(
            "no pending wait for token `{token}`"
        )))
    }

    async fn find_wait(&self, token: &str) -> Result<Option<PendingWait>, StorageError> {
        let guard = self.sessions.lock().unwrap();
        Ok(guard
            .iter()
            .flat_map(|(id, d)| d.pending_waits(id))
            .find(|w| w.token == token))
    }

    async fn list_waiting(
        &self,
        session: Option<&SessionId>,
    ) -> Result<Vec<PendingWait>, StorageError> {
        let guard = self.sessions.lock().unwrap();
        let mut waits: Vec<PendingWait> = guard
            .iter()
            .filter(|(id, _)| session.is_none_or(|s| s == *id))
            .flat_map(|(id, d)| d.pending_waits(id))
            .collect();
        waits.sort_by(|a, b| a.token.cmp(&b.token));
        Ok(waits)
    }

    async fn clear_session(&self, session: &SessionId) -> Result<(), StorageError> {
        self.sessions.lock().unwrap().remove(session);
        Ok(())
    }
}

/// [`Storage`] in files, written to a temporary file, `fsync`ed and renamed into place.
///
/// Each session with a batch in flight has one `<session_id>.durable.json` file in `dir`.
/// Session ids must satisfy [`SessionId::is_path_safe`].
///
/// Every change to a session's file holds an OS lock on `.<session_id>.lock` beside it, so
/// writers in other processes, or other `FileStorage`s on the same directory, wait their turn
/// and never lose each other's changes. Reads take no lock: a file is only ever replaced whole.
#[derive(Clone, Debug)]
pub struct FileStorage {
    dir: PathBuf,
}

const SUFFIX: &str = ".durable.json";

/// A session's lock, held until dropped.
struct SessionLock(#[allow(dead_code)] File);

impl FileStorage {
    /// Opens (or creates) file storage in `dir`.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, StorageError> {
        let dir = dir.into();
        fs::create_dir_all(&dir).map_err(|e| StorageError::Io(e.to_string()))?;
        Ok(Self { dir })
    }

    /// The directory holding the files.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path_for(dir: &Path, session: &SessionId) -> Result<PathBuf, StorageError> {
        if !session.is_path_safe() {
            return Err(StorageError::InvalidKey(format!(
                "session id `{}` is not path-safe",
                session.as_str()
            )));
        }
        Ok(dir.join(format!("{}{SUFFIX}", session.as_str())))
    }

    fn lock_path(dir: &Path, session: &SessionId) -> Result<PathBuf, StorageError> {
        Self::path_for(dir, session)?;
        Ok(dir.join(format!(".{}.lock", session.as_str())))
    }

    /// Waits for the session's lock: other processes hold it for one read-modify-write.
    fn lock(dir: &Path, session: &SessionId) -> Result<SessionLock, StorageError> {
        let path = Self::lock_path(dir, session)?;
        let io = |e: std::io::Error| StorageError::Io(e.to_string());
        loop {
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .map_err(io)?;
            file.lock().map_err(io)?;
            // The holder before removed the file as it let go: lock the one at `path` now.
            if is_at(&file, &path) {
                return Ok(SessionLock(file));
            }
        }
    }

    fn read_file(path: &Path) -> Result<Option<SessionData>, StorageError> {
        match fs::read(path) {
            Ok(bytes) => {
                let version = serde_json::from_slice::<Value>(&bytes)
                    .ok()
                    .and_then(|v| v["version"].as_u64());
                if version != Some(u64::from(VERSION)) {
                    return Err(StorageError::Corrupt(format!(
                        "{}: not version {VERSION} data",
                        path.display()
                    )));
                }
                let data: SessionData = serde_json::from_slice(&bytes)
                    .map_err(|e| StorageError::Corrupt(format!("{}: {e}", path.display())))?;
                Ok(Some(data))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(StorageError::Io(e.to_string())),
        }
    }

    fn write_file_atomic(dir: &Path, path: &Path, data: &SessionData) -> Result<(), StorageError> {
        let bytes = serde_json::to_vec(data).map_err(|e| StorageError::Io(e.to_string()))?;
        let tmp = dir.join(format!(".tmp-{}.durable", new_id()));
        {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .map_err(|e| StorageError::Io(e.to_string()))?;
            f.write_all(&bytes)
                .map_err(|e| StorageError::Io(e.to_string()))?;
            f.sync_all().map_err(|e| StorageError::Io(e.to_string()))?;
        }
        if let Err(e) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(StorageError::Io(e.to_string()));
        }
        sync_dir(dir);
        Ok(())
    }

    fn list_session_files(dir: &Path) -> Result<Vec<(SessionId, PathBuf)>, StorageError> {
        let mut out = Vec::new();
        let entries = match fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(StorageError::Io(e.to_string())),
        };
        for entry in entries {
            let entry = entry.map_err(|e| StorageError::Io(e.to_string()))?;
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

/// Whether `file` is still the file at `path`, and not one removed from under it.
#[cfg(unix)]
fn is_at(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), fs::metadata(path)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// Elsewhere a file open here cannot be removed, so it is the one at `path`.
#[cfg(not(unix))]
fn is_at(_: &File, _: &Path) -> bool {
    true
}

fn sync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

#[async_trait]
impl Storage for FileStorage {
    async fn load_batch(
        &self,
        key: &BatchKey,
    ) -> Result<BTreeMap<String, CallEntry>, StorageError> {
        let dir = self.dir.clone();
        let key = key.clone();
        tokio::task::spawn_blocking(move || {
            let path = Self::path_for(&dir, &key.session)?;
            Ok(Self::read_file(&path)?
                .map(|d| d.calls(&key))
                .unwrap_or_default())
        })
        .await
        .map_err(|e| StorageError::Io(e.to_string()))?
    }

    async fn record_call(
        &self,
        key: &BatchKey,
        call_id: &str,
        entry: CallEntry,
    ) -> Result<(), StorageError> {
        let dir = self.dir.clone();
        let key = key.clone();
        let call_id = call_id.to_string();
        tokio::task::spawn_blocking(move || {
            let path = Self::path_for(&dir, &key.session)?;
            let _lock = Self::lock(&dir, &key.session)?;
            // Data this version can't read is replaced by the new batch's.
            let old = Self::read_file(&path).ok().flatten();
            let data = SessionData::record(old, &key, &call_id, entry);
            Self::write_file_atomic(&dir, &path, &data)
        })
        .await
        .map_err(|e| StorageError::Io(e.to_string()))?
    }

    async fn answer_wait(
        &self,
        token: &str,
        decision: WaitDecision,
    ) -> Result<PendingWait, StorageError> {
        let dir = self.dir.clone();
        let token = token.to_string();
        tokio::task::spawn_blocking(move || {
            for (session_id, path) in Self::list_session_files(&dir)? {
                let _lock = Self::lock(&dir, &session_id)?;
                let Some(mut data) = Self::read_file(&path)? else {
                    continue;
                };
                if let Some(wait) = data.answer_wait(&session_id, &token, &decision) {
                    Self::write_file_atomic(&dir, &path, &data)?;
                    return Ok(wait);
                }
            }
            Err(StorageError::NotFound(format!(
                "no pending wait for token `{token}`"
            )))
        })
        .await
        .map_err(|e| StorageError::Io(e.to_string()))?
    }

    async fn find_wait(&self, token: &str) -> Result<Option<PendingWait>, StorageError> {
        Ok(self
            .list_waiting(None)
            .await?
            .into_iter()
            .find(|w| w.token == token))
    }

    async fn list_waiting(
        &self,
        session: Option<&SessionId>,
    ) -> Result<Vec<PendingWait>, StorageError> {
        let dir = self.dir.clone();
        let session = session.cloned();
        tokio::task::spawn_blocking(move || {
            let files = match session {
                Some(id) => vec![(id.clone(), Self::path_for(&dir, &id)?)],
                None => Self::list_session_files(&dir)?,
            };
            let mut waits = Vec::new();
            for (id, path) in files {
                if let Some(data) = Self::read_file(&path)? {
                    waits.extend(data.pending_waits(&id));
                }
            }
            waits.sort_by(|a, b| a.token.cmp(&b.token));
            Ok(waits)
        })
        .await
        .map_err(|e| StorageError::Io(e.to_string()))?
    }

    async fn clear_session(&self, session: &SessionId) -> Result<(), StorageError> {
        let dir = self.dir.clone();
        let session = session.clone();
        tokio::task::spawn_blocking(move || {
            let path = Self::path_for(&dir, &session)?;
            let lock = Self::lock(&dir, &session)?;
            let removed = match fs::remove_file(&path) {
                Ok(()) => {
                    sync_dir(&dir);
                    Ok(())
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(StorageError::Io(e.to_string())),
            };
            // Removed while held, so the lock files don't pile up; a writer waiting on it
            // finds it gone and locks a new one. Where an open file can't be removed, it stays.
            let _ = fs::remove_file(Self::lock_path(&dir, &session)?);
            drop(lock);
            removed
        })
        .await
        .map_err(|e| StorageError::Io(e.to_string()))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize, Deserialize)]
    struct Kept(#[serde(with = "tool_result_serde")] ToolResult);

    #[test]
    fn a_kept_result_has_its_media_and_an_older_one_reads() {
        let result = ToolResult::ok("a.png").with_media(Media::base64("image/png", "iVBO"));
        let kept = serde_json::to_string(&Kept(result.clone())).unwrap();
        assert_eq!(serde_json::from_str::<Kept>(&kept).unwrap().0, result);
        let old: Kept = serde_json::from_str(r#"{"output":"a","is_error":true}"#).unwrap();
        assert_eq!(old.0, ToolResult::error("a"));
    }
}
