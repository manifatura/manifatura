//! Conformance checks for a [`Journal`]: every promise the trait's docs make, run against any
//! implementation.

use std::sync::Arc;

use manifatura_actions::{CallKey, Found, Journal, JournalError, Recorded};
use manifatura_core::{SessionId, ToolCall, ToolFailure, ToolResult};
use serde_json::{Value, json};

use crate::report::{Check, Fail, Outcome, Report, ensure, ensure_eq};

/// Checks that a [`Journal`] keeps the contract its trait's docs state, for an implementation
/// in this repository or in another one. Each check runs against a new, empty journal from
/// `fresh`. A check that panics or hangs fails with a reason, and the others still run.
///
/// ```no_run
/// # async fn f() {
/// use std::sync::Arc;
///
/// use manifatura_actions::{Journal, MemoryJournal};
/// use manifatura_testing::JournalChecks;
///
/// JournalChecks::new(|| Arc::new(MemoryJournal::new()) as Arc<dyn Journal>)
///     .run()
///     .await
///     .assert_passed();
/// # }
/// ```
pub struct JournalChecks {
    fresh: Box<dyn Fn() -> Arc<dyn Journal> + Send + Sync>,
}

impl std::fmt::Debug for JournalChecks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JournalChecks").finish_non_exhaustive()
    }
}

type JournalCheck = Check<Arc<dyn Journal>>;

macro_rules! check {
    ($name:ident) => {
        (stringify!($name), |journal| Box::pin($name(journal)) as _)
    };
}

fn checks() -> Vec<(&'static str, JournalCheck)> {
    vec![
        check!(a_call_nothing_was_recorded_for_is_new),
        check!(a_recorded_call_comes_back_unchanged_with_its_writes),
        check!(a_failed_outcome_comes_back_unchanged),
        check!(a_started_call_is_started),
        check!(another_tool_or_other_input_under_the_same_key_is_changed),
        check!(the_order_of_an_objects_keys_does_not_matter),
        check!(sessions_and_batches_are_kept_apart),
    ]
}

impl JournalChecks {
    /// Checks the journals `fresh` gives: a new, empty one for each check.
    pub fn new<F>(fresh: F) -> Self
    where
        F: Fn() -> Arc<dyn Journal> + Send + Sync + 'static,
    {
        Self {
            fresh: Box::new(fresh),
        }
    }

    /// Runs every check and reports what each found.
    pub async fn run(self) -> Report {
        let mut report = Report::default();
        for (name, check) in checks() {
            report.run(name, check((self.fresh)())).await;
        }
        report
    }
}

// Helpers.

impl From<JournalError> for Fail {
    fn from(e: JournalError) -> Self {
        Fail::Failed(format!("unexpected journal error: {e}"))
    }
}

fn key(session: &str, batch: &str, call: &str) -> CallKey {
    CallKey::new(SessionId::from(session), batch, call)
}

fn call(name: &str, input: Value) -> ToolCall {
    ToolCall {
        id: "c1".into(),
        name: name.into(),
        input,
    }
}

fn completed() -> Recorded {
    let mut r = Recorded::new(Ok(ToolResult::ok("done")));
    r.state_writes = vec![("k".into(), json!(1)), ("k".into(), json!(2))];
    r.custom = vec![("audit".into(), json!({"n": 1}))];
    r
}

// The checks.

async fn a_call_nothing_was_recorded_for_is_new(journal: Arc<dyn Journal>) -> Outcome {
    let found = journal
        .lookup(&key("s", "b", "c1"), &call("echo", json!({})))
        .await?;
    ensure_eq!(found, Found::New, "a call never recorded");
    Ok(())
}

async fn a_recorded_call_comes_back_unchanged_with_its_writes(
    journal: Arc<dyn Journal>,
) -> Outcome {
    let (k, c) = (key("s", "b", "c1"), call("echo", json!({"x": [1, 2]})));
    journal.start(&k, &c).await?;
    journal.record(&k, &c, &completed()).await?;
    ensure_eq!(
        journal.lookup(&k, &c).await?,
        Found::Completed(completed()),
        "a call recorded with its writes"
    );
    Ok(())
}

async fn a_failed_outcome_comes_back_unchanged(journal: Arc<dyn Journal>) -> Outcome {
    let (k, c) = (key("s", "b", "c1"), call("echo", json!({})));
    let failed = Recorded::new(Err(ToolFailure::Denied {
        reason: "no".into(),
    }));
    journal.start(&k, &c).await?;
    journal.record(&k, &c, &failed).await?;
    ensure_eq!(
        journal.lookup(&k, &c).await?,
        Found::Completed(failed),
        "a call recorded with a failure"
    );
    Ok(())
}

async fn a_started_call_is_started(journal: Arc<dyn Journal>) -> Outcome {
    let (k, c) = (key("s", "b", "c1"), call("echo", json!({})));
    journal.start(&k, &c).await?;
    let found = journal.lookup(&k, &c).await?;
    ensure!(
        matches!(found, Found::Started(_)),
        "a call marked started and not recorded: got {found:?}"
    );
    Ok(())
}

async fn another_tool_or_other_input_under_the_same_key_is_changed(
    journal: Arc<dyn Journal>,
) -> Outcome {
    let k = key("s", "b", "c1");
    let c = call("echo", json!({"x": 1}));
    journal.start(&k, &c).await?;
    journal.record(&k, &c, &completed()).await?;
    ensure_eq!(
        journal.lookup(&k, &call("other", json!({"x": 1}))).await?,
        Found::Changed,
        "another tool under a recorded call's key"
    );
    ensure_eq!(
        journal.lookup(&k, &call("echo", json!({"x": 2}))).await?,
        Found::Changed,
        "other input under a recorded call's key"
    );
    let arr = key("s", "b", "c2");
    let ordered = call("echo", json!({"x": [1, 2]}));
    journal.start(&arr, &ordered).await?;
    ensure_eq!(
        journal
            .lookup(&arr, &call("echo", json!({"x": [2, 1]})))
            .await?,
        Found::Changed,
        "an array's items in another order"
    );
    Ok(())
}

async fn the_order_of_an_objects_keys_does_not_matter(journal: Arc<dyn Journal>) -> Outcome {
    let k = key("s", "b", "c1");
    let input: Value = serde_json::from_str(r#"{"a": 1, "b": 2}"#).unwrap();
    let reordered: Value = serde_json::from_str(r#"{"b": 2, "a": 1}"#).unwrap();
    journal.start(&k, &call("echo", input.clone())).await?;
    journal
        .record(&k, &call("echo", input), &completed())
        .await?;
    ensure_eq!(
        journal.lookup(&k, &call("echo", reordered)).await?,
        Found::Completed(completed()),
        "the same object with its keys in another order"
    );
    Ok(())
}

async fn sessions_and_batches_are_kept_apart(journal: Arc<dyn Journal>) -> Outcome {
    let c = call("echo", json!({}));
    let k = key("s", "b", "c1");
    journal.start(&k, &c).await?;
    journal.record(&k, &c, &completed()).await?;
    ensure_eq!(
        journal.lookup(&key("t", "b", "c1"), &c).await?,
        Found::New,
        "the same call id in another session"
    );
    ensure_eq!(
        journal.lookup(&key("s", "b2", "c1"), &c).await?,
        Found::New,
        "the same call id in another batch"
    );
    Ok(())
}
