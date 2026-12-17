//! Conformance checks for custom [`Journal`] implementations.
//!
//! Available under the `testing` feature so external backends (SQLite, Postgres, Redis, etc.) can
//! verify they uphold the [`Journal`] contract without introducing a circular dependency on
//! `manifatura-testing`.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use manifatura_core::{SessionId, ToolResult};
use serde_json::json;

use crate::journal::{BatchKey, CallRecord, Journal, JournalError, WaitDecision};

/// One check result from [`JournalChecks::run`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckFailure {
    /// The check's name.
    pub name: &'static str,
    /// Why it failed.
    pub message: String,
}

/// The outcome of running [`JournalChecks`].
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
                "{} journal conformance check(s) failed:\n{}",
                self.failed.len(),
                lines.join("\n")
            );
        }
    }
}

type MakeJournal =
    Box<dyn Fn() -> Pin<Box<dyn Future<Output = Arc<dyn Journal>> + Send>> + Send + Sync>;

/// Executable conformance suite verifying a [`Journal`] backend against its documented contract.
pub struct JournalChecks {
    make: MakeJournal,
}

impl fmt::Debug for JournalChecks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JournalChecks").finish_non_exhaustive()
    }
}

impl JournalChecks {
    /// Creates a conformance runner. `make` must return a fresh, empty [`Journal`] per check.
    pub fn new<F, Fut>(make: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Arc<dyn Journal>> + Send + 'static,
    {
        Self {
            make: Box::new(move || Box::pin(make())),
        }
    }

    /// Runs every contract check and returns a [`Report`].
    pub async fn run(&self) -> Report {
        let mut report = Report::default();
        self.check(
            &mut report,
            "round_trip_started_and_completed",
            check_round_trip,
        )
        .await;
        self.check(&mut report, "wait_index_and_answer_once", check_wait_answer)
            .await;
        self.check(
            &mut report,
            "batch_key_isolates_message_and_branch",
            check_batch_isolation,
        )
        .await;
        self.check(&mut report, "clear_batch_and_clear_session", check_clear)
            .await;
        report
    }

    async fn check<F, Fut>(&self, report: &mut Report, name: &'static str, f: F)
    where
        F: FnOnce(Arc<dyn Journal>) -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        let journal = (self.make)().await;
        match f(journal).await {
            Ok(()) => report.passed.push(name),
            Err(message) => report.failed.push(CheckFailure { name, message }),
        }
    }
}

async fn check_round_trip(j: Arc<dyn Journal>) -> Result<(), String> {
    let key = BatchKey::new(SessionId::from("s1"), "msg-1", None);
    let empty = j.load_batch(&key).await.map_err(|e| e.to_string())?;
    if !empty.is_empty() {
        return Err(format!("expected empty batch, got {empty:?}"));
    }
    j.record_call(&key, "c1", "read", CallRecord::Started)
        .await
        .map_err(|e| e.to_string())?;
    let loaded = j.load_batch(&key).await.map_err(|e| e.to_string())?;
    if loaded.get("c1") != Some(&CallRecord::Started) {
        return Err(format!("expected Started, got {loaded:?}"));
    }
    let completed = CallRecord::Completed {
        result: ToolResult::ok("hello"),
        state_writes: vec![("k".into(), json!(1))],
        custom: vec![("tag".into(), json!("v"))],
    };
    j.record_call(&key, "c1", "read", completed.clone())
        .await
        .map_err(|e| e.to_string())?;
    let loaded = j.load_batch(&key).await.map_err(|e| e.to_string())?;
    if loaded.get("c1") != Some(&completed) {
        return Err(format!("expected Completed, got {loaded:?}"));
    }
    Ok(())
}

async fn check_wait_answer(j: Arc<dyn Journal>) -> Result<(), String> {
    let s1 = SessionId::from("s1");
    let s2 = SessionId::from("s2");
    let k1 = BatchKey::new(s1.clone(), "m1", None);
    let k2 = BatchKey::new(s2.clone(), "m2", None);

    j.record_call(
        &k1,
        "c1",
        "exec",
        CallRecord::Waiting {
            token: "tok-1".into(),
            kind: "approval".into(),
            data: json!({"cmd": "ls"}),
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    j.record_call(
        &k2,
        "c2",
        "exec",
        CallRecord::Waiting {
            token: "tok-2".into(),
            kind: "approval".into(),
            data: json!({"cmd": "pwd"}),
        },
    )
    .await
    .map_err(|e| e.to_string())?;

    let all = j.list_waiting(None).await.map_err(|e| e.to_string())?;
    if all.len() != 2 {
        return Err(format!("expected 2 waits, got {all:?}"));
    }
    let only_s1 = j.list_waiting(Some(&s1)).await.map_err(|e| e.to_string())?;
    if only_s1.len() != 1 || only_s1[0].token != "tok-1" {
        return Err(format!("expected only tok-1 for s1, got {only_s1:?}"));
    }
    let found = j.find_wait("tok-1").await.map_err(|e| e.to_string())?;
    if found.as_ref().map(|w| w.call_id.as_str()) != Some("c1") {
        return Err(format!("find_wait returned {found:?}"));
    }

    let answered = j
        .answer_wait("tok-1", WaitDecision::Allow)
        .await
        .map_err(|e| e.to_string())?;
    if answered.session != s1 || answered.call_id != "c1" {
        return Err(format!("unexpected answered wait: {answered:?}"));
    }
    // Second answer must return NotFound.
    match j.answer_wait("tok-1", WaitDecision::Allow).await {
        Err(JournalError::NotFound(_)) => {}
        other => return Err(format!("expected NotFound on second answer, got {other:?}")),
    }
    // No longer pending.
    if j.find_wait("tok-1")
        .await
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return Err("answered wait still returned by find_wait".into());
    }
    let batch = j.load_batch(&k1).await.map_err(|e| e.to_string())?;
    if batch.get("c1")
        != Some(&CallRecord::Answered {
            token: "tok-1".into(),
            decision: WaitDecision::Allow,
        })
    {
        return Err(format!("expected Answered in batch, got {batch:?}"));
    }
    Ok(())
}

async fn check_batch_isolation(j: Arc<dyn Journal>) -> Result<(), String> {
    let s = SessionId::from("s-iso");
    let k_orig = BatchKey::new(s.clone(), "m1", None);
    let k_branched = BatchKey::new(s.clone(), "m1", Some("branch-1".into()));
    let k_other_msg = BatchKey::new(s, "m2", None);

    j.record_call(&k_orig, "c1", "read", CallRecord::Started)
        .await
        .map_err(|e| e.to_string())?;
    if !j
        .load_batch(&k_branched)
        .await
        .map_err(|e| e.to_string())?
        .is_empty()
    {
        return Err("different last_branch leaked checkpoint".into());
    }
    if !j
        .load_batch(&k_other_msg)
        .await
        .map_err(|e| e.to_string())?
        .is_empty()
    {
        return Err("different message_entry leaked checkpoint".into());
    }
    Ok(())
}

async fn check_clear(j: Arc<dyn Journal>) -> Result<(), String> {
    let s = SessionId::from("s-clear");
    let k1 = BatchKey::new(s.clone(), "m1", None);
    let k2 = BatchKey::new(s.clone(), "m2", None);
    j.record_call(&k1, "c1", "read", CallRecord::Started)
        .await
        .map_err(|e| e.to_string())?;
    j.record_call(
        &k2,
        "c2",
        "exec",
        CallRecord::Waiting {
            token: "tok-c".into(),
            kind: "approval".into(),
            data: json!({}),
        },
    )
    .await
    .map_err(|e| e.to_string())?;

    j.clear_batch(&k1).await.map_err(|e| e.to_string())?;
    if !j
        .load_batch(&k1)
        .await
        .map_err(|e| e.to_string())?
        .is_empty()
    {
        return Err("k1 not cleared".into());
    }
    if j.load_batch(&k2)
        .await
        .map_err(|e| e.to_string())?
        .is_empty()
    {
        return Err("k2 was unexpectedly cleared".into());
    }

    j.clear_session(&s).await.map_err(|e| e.to_string())?;
    if !j
        .load_batch(&k2)
        .await
        .map_err(|e| e.to_string())?
        .is_empty()
    {
        return Err("session not cleared".into());
    }
    if !j
        .list_waiting(Some(&s))
        .await
        .map_err(|e| e.to_string())?
        .is_empty()
    {
        return Err("pending waits survived clear_session".into());
    }
    Ok(())
}
