//! Conformance checks for [`Storage`] implementations.
//!
//! Available under the `testing` feature so other backends (SQLite, Postgres, Redis) can check
//! they keep the [`Storage`] contract.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use manifatura_core::{SessionId, ToolCall, ToolFailure, ToolResult};
use serde_json::json;

use crate::storage::{
    BatchKey, CallEntry, CallRecord, ShownQuestion, Storage, StorageError, WaitDecision,
};

/// One check result from [`StorageChecks::run`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckFailure {
    /// The check's name.
    pub name: &'static str,
    /// Why it failed.
    pub message: String,
}

/// The outcome of running [`StorageChecks`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Names of checks that passed.
    pub passed: Vec<&'static str>,
    /// Checks that failed.
    pub failed: Vec<CheckFailure>,
}

impl Report {
    /// Panics with every failure if any check did not pass.
    pub fn assert_passed(&self) {
        if !self.failed.is_empty() {
            let lines: Vec<String> = self
                .failed
                .iter()
                .map(|f| format!("- {}: {}", f.name, f.message))
                .collect();
            panic!(
                "{} storage conformance check(s) failed:\n{}",
                self.failed.len(),
                lines.join("\n")
            );
        }
    }
}

type MakeStorage =
    Box<dyn Fn() -> Pin<Box<dyn Future<Output = Arc<dyn Storage>> + Send>> + Send + Sync>;

/// Executable conformance suite verifying a [`Storage`] backend against its documented contract.
pub struct StorageChecks {
    make: MakeStorage,
}

impl fmt::Debug for StorageChecks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StorageChecks").finish_non_exhaustive()
    }
}

impl StorageChecks {
    /// Creates a conformance runner. `make` must return a fresh, empty [`Storage`] per check.
    pub fn new<F, Fut>(make: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Arc<dyn Storage>> + Send + 'static,
    {
        Self {
            make: Box::new(move || Box::pin(make())),
        }
    }

    /// Runs every contract check and returns a [`Report`].
    pub async fn run(&self) -> Report {
        let mut report = Report::default();
        self.check(&mut report, "round_trip", check_round_trip)
            .await;
        self.check(&mut report, "wait_index_and_answer_once", check_wait_answer)
            .await;
        self.check(&mut report, "one_batch_per_session", check_one_batch)
            .await;
        self.check(&mut report, "clear_session", check_clear).await;
        report
    }

    async fn check<F, Fut>(&self, report: &mut Report, name: &'static str, f: F)
    where
        F: FnOnce(Arc<dyn Storage>) -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        let storage = (self.make)().await;
        match f(storage).await {
            Ok(()) => report.passed.push(name),
            Err(message) => report.failed.push(CheckFailure { name, message }),
        }
    }
}

fn call(id: &str, name: &str, input: serde_json::Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        input,
    }
}

fn err(e: StorageError) -> String {
    e.to_string()
}

/// Keeps `c` at `record` in `key`, with no code, never started.
async fn put(
    j: &dyn Storage,
    key: &BatchKey,
    c: &ToolCall,
    record: CallRecord,
) -> Result<(), StorageError> {
    j.record_call(key, &c.id, CallEntry::new(c, record, None, 0))
        .await
}

async fn check_round_trip(j: Arc<dyn Storage>) -> Result<(), String> {
    let key = BatchKey::new(SessionId::from("s1"), "msg-1");
    let c1 = call("c1", "read", json!({"path": "a", "n": [1, 2]}));
    let empty = j.load_batch(&key).await.map_err(err)?;
    if !empty.is_empty() {
        return Err(format!("expected empty batch, got {empty:?}"));
    }
    put(j.as_ref(), &key, &c1, CallRecord::Started)
        .await
        .map_err(err)?;
    let loaded = j.load_batch(&key).await.map_err(err)?;
    let entry = loaded.get("c1").ok_or("c1 not recorded")?;
    if entry.record != CallRecord::Started || !entry.is_for(&c1) {
        return Err(format!("expected c1 started, got {entry:?}"));
    }
    // What recorded it and how often it started are kept as given.
    let kept = CallEntry::new(&c1, CallRecord::Started, Some("v2".into()), 3);
    j.record_call(&key, "c1", kept.clone()).await.map_err(err)?;
    let loaded = j.load_batch(&key).await.map_err(err)?;
    if loaded.get("c1") != Some(&kept) {
        return Err(format!("expected {kept:?}, got {loaded:?}"));
    }
    for record in [
        CallRecord::Completed {
            result: ToolResult::ok("hello"),
            state_writes: vec![("k".into(), json!(1))],
            custom: vec![("tag".into(), json!("v"))],
        },
        CallRecord::Failed {
            failure: ToolFailure::Denied {
                reason: "no".into(),
            },
        },
    ] {
        put(j.as_ref(), &key, &c1, record.clone())
            .await
            .map_err(err)?;
        let loaded = j.load_batch(&key).await.map_err(err)?;
        if loaded.get("c1").map(|e| &e.record) != Some(&record) {
            return Err(format!("expected {record:?}, got {loaded:?}"));
        }
    }
    Ok(())
}

async fn check_wait_answer(j: Arc<dyn Storage>) -> Result<(), String> {
    let s1 = SessionId::from("s1");
    let s2 = SessionId::from("s2");
    let k1 = BatchKey::new(s1.clone(), "m1");
    let k2 = BatchKey::new(s2.clone(), "m2");
    let waiting = |token: &str| CallRecord::Waiting {
        token: token.into(),
        kind: "approval".into(),
        data: json!({}),
    };
    let c1 = call("c1", "exec", json!({}));
    let mut entry = CallEntry::new(&c1, waiting("tok-1"), Some("v2".into()), 3);
    entry.asked = vec!["review".into(), "approval".into()];
    entry.answers = vec![WaitDecision::AllowAlways {
        scope: "exec".into(),
    }];
    let shown = |kind: &str| ShownQuestion {
        kind: kind.into(),
        scope: "exec".into(),
        reason: Some("it asks".into()),
    };
    entry.shown = vec![shown("review"), shown("approval")];
    entry.approved = vec![shown("earlier")];
    j.record_call(&k1, &c1.id, entry.clone())
        .await
        .map_err(err)?;
    put(
        j.as_ref(),
        &k2,
        &call("c2", "exec", json!({})),
        waiting("tok-2"),
    )
    .await
    .map_err(err)?;

    let all = j.list_waiting(None).await.map_err(err)?;
    if all.len() != 2 {
        return Err(format!("expected 2 waits, got {all:?}"));
    }
    let only_s1 = j.list_waiting(Some(&s1)).await.map_err(err)?;
    if only_s1.len() != 1 || only_s1[0].token != "tok-1" {
        return Err(format!("expected only tok-1 for s1, got {only_s1:?}"));
    }
    let found = j.find_wait("tok-1").await.map_err(err)?;
    if found.as_ref().map(|w| w.call_id.as_str()) != Some("c1") {
        return Err(format!("find_wait returned {found:?}"));
    }
    let answered = j
        .answer_wait("tok-1", WaitDecision::Allow)
        .await
        .map_err(err)?;
    if answered.session != s1 || answered.call_id != "c1" {
        return Err(format!("unexpected answered wait: {answered:?}"));
    }
    match j.answer_wait("tok-1", WaitDecision::Allow).await {
        Err(StorageError::NotFound(_)) => {}
        other => return Err(format!("expected NotFound on second answer, got {other:?}")),
    }
    if j.find_wait("tok-1").await.map_err(err)?.is_some() {
        return Err("answered wait still returned by find_wait".into());
    }
    let batch = j.load_batch(&k1).await.map_err(err)?;
    entry.record = CallRecord::Answered {
        token: "tok-1".into(),
        decision: WaitDecision::Allow,
    };
    if batch.get("c1") != Some(&entry) {
        return Err(format!(
            "expected only the record to change, to Answered: {entry:?}, got {batch:?}"
        ));
    }
    Ok(())
}

async fn check_one_batch(j: Arc<dyn Storage>) -> Result<(), String> {
    let s = SessionId::from("s-one");
    let first = BatchKey::new(s.clone(), "m1");
    let second = BatchKey::new(s, "m2");
    let other = BatchKey::new(SessionId::from("s-other"), "m1");
    let c = call("c1", "read", json!({}));
    put(j.as_ref(), &first, &c, CallRecord::Started)
        .await
        .map_err(err)?;
    put(j.as_ref(), &other, &c, CallRecord::Started)
        .await
        .map_err(err)?;
    if !j.load_batch(&second).await.map_err(err)?.is_empty() {
        return Err("another batch's calls leaked".into());
    }
    put(j.as_ref(), &second, &c, CallRecord::Started)
        .await
        .map_err(err)?;
    if !j.load_batch(&first).await.map_err(err)?.is_empty() {
        return Err("a call of a new batch didn't drop the session's previous one".into());
    }
    if j.load_batch(&other).await.map_err(err)?.is_empty() {
        return Err("another session's batch was dropped".into());
    }
    Ok(())
}

async fn check_clear(j: Arc<dyn Storage>) -> Result<(), String> {
    let s = SessionId::from("s-clear");
    let k = BatchKey::new(s.clone(), "m1");
    put(
        j.as_ref(),
        &k,
        &call("c2", "exec", json!({})),
        CallRecord::Waiting {
            token: "tok-c".into(),
            kind: "approval".into(),
            data: json!({}),
        },
    )
    .await
    .map_err(err)?;
    j.clear_session(&s).await.map_err(err)?;
    if !j.load_batch(&k).await.map_err(err)?.is_empty() {
        return Err("session not cleared".into());
    }
    if !j.list_waiting(Some(&s)).await.map_err(err)?.is_empty() {
        return Err("pending waits survived clear_session".into());
    }
    Ok(())
}
