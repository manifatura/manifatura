//! Conformance checks for a [`Store`]: every promise the trait's docs make, run against any
//! implementation.

use std::sync::Arc;

use futures_util::future::{BoxFuture, join_all};
use serde_json::json;

use crate::report::{Check, Fail, Outcome, Report, ensure, ensure_eq};
use manifatura_core::{Content, EffortChoice, Media, Message, ModelCall, Role, Timing, Usage};
use manifatura_core::{Entry, Lineage, Record, SessionId, Store, StoreError};

/// Opens a handle on the storage of one check.
type Open = Arc<dyn Fn() -> Arc<dyn Store> + Send + Sync>;

/// Checks that a [`Store`] keeps the contract its trait's docs state, for an implementation
/// in this repository or in another one. Each check runs against new, empty storage; a check
/// that panics or hangs fails with a reason, and the others still run.
///
/// ```no_run
/// # async fn f() {
/// use std::sync::Arc;
///
/// use manifatura_testing::StoreChecks;
/// use manifatura_core::{MemoryStore, Store};
///
/// StoreChecks::new(|| {
///     let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
///     move || store.clone()
/// })
/// .deletes()
/// .run()
/// .await
/// .assert_passed();
/// # }
/// ```
pub struct StoreChecks {
    fresh: Box<dyn Fn() -> Open + Send + Sync>,
    deletes: bool,
    shared: bool,
}

impl std::fmt::Debug for StoreChecks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreChecks")
            .field("deletes", &self.deletes)
            .field("shared", &self.shared)
            .finish_non_exhaustive()
    }
}

/// What a check needs of the store.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Need {
    Any,
    Deletes,
    NoDeletes,
    Shared,
}

type StoreCheck = Check<Open>;

macro_rules! check {
    ($need:expr, $name:ident) => {
        (stringify!($name), $need, |open| Box::pin($name(open)) as _)
    };
}

fn checks() -> Vec<(&'static str, Need, StoreCheck)> {
    use Need::*;
    vec![
        check!(Any, appends_come_back_in_order),
        check!(Any, every_record_comes_back_unchanged),
        check!(Any, a_session_never_written_is_empty_and_not_listed),
        check!(
            Any,
            list_gives_every_session_with_its_agent_label_and_lineage
        ),
        check!(Any, a_store_opened_again_loads_what_was_appended),
        check!(Any, sessions_are_kept_apart),
        check!(Any, every_path_safe_id_is_taken),
        check!(Any, an_unsafe_id_is_kept_apart_or_refused),
        check!(Any, a_claim_is_undone_by_its_release),
        check!(Any, appends_to_different_sessions_at_once_all_land),
        check!(Deletes, a_deleted_session_is_gone),
        check!(NoDeletes, delete_is_refused),
        check!(Shared, claims_are_counted_and_another_handle_is_refused),
    ]
}

impl StoreChecks {
    /// Checks the storage `fresh` gives: for each check, a way to open the same new, empty
    /// storage as many times as the check asks. Two handles stand for two processes, and
    /// opening again after dropping a handle stands for a restart.
    pub fn new<F, O>(fresh: F) -> Self
    where
        F: Fn() -> O + Send + Sync + 'static,
        O: Fn() -> Arc<dyn Store> + Send + Sync + 'static,
    {
        Self {
            fresh: Box::new(move || Arc::new(fresh()) as Open),
            deletes: false,
            shared: false,
        }
    }

    /// The store deletes sessions. Without this, `delete` is expected to refuse.
    pub fn deletes(mut self) -> Self {
        self.deletes = true;
        self
    }

    /// Handles on the same storage refuse each other's claims, as a shared directory does.
    pub fn shared(mut self) -> Self {
        self.shared = true;
        self
    }

    /// Runs every check and reports what each found.
    pub async fn run(self) -> Report {
        let mut report = Report::default();
        for (name, need, check) in checks() {
            let skip = match need {
                Need::Deletes if !self.deletes => Some("the store does not delete"),
                Need::NoDeletes if self.deletes => Some("the store deletes"),
                Need::Shared if !self.shared => Some("the store is not shared"),
                _ => None,
            };
            if let Some(reason) = skip {
                report.skip(name, reason);
                continue;
            }
            let open = (self.fresh)();
            report.run(name, check(open)).await;
        }
        report
    }
}

// Helpers.

impl From<StoreError> for Fail {
    fn from(e: StoreError) -> Self {
        Fail::Failed(format!("unexpected store error: {e}"))
    }
}

fn header(agent: &str) -> Entry {
    Entry::new(
        None,
        Record::Header {
            v: manifatura_core::RECORD_VERSION,
            agent: agent.into(),
            lineage: None,
        },
    )
}

/// A short session: a header, then `n` messages, each following the one before.
fn session(n: usize) -> Vec<Entry> {
    let mut entries = vec![header("agent")];
    for i in 0..n {
        let parent = entries.last().map(|e| e.id.clone());
        entries.push(Entry::new(
            parent,
            Record::Message {
                message: Message::user(format!("message {i}")),
            },
        ));
    }
    entries
}

/// A lineage from its stored form, the only way to build one outside core.
fn lineage(value: serde_json::Value) -> Lineage {
    serde_json::from_value(value).expect("a lineage in its stored form")
}

fn label(name: &str) -> Entry {
    Entry::new(None, Record::Label { name: name.into() })
}

fn listed(open: &Open) -> BoxFuture<'static, Result<Vec<SessionId>, StoreError>> {
    let store = open();
    Box::pin(async move { Ok(store.list().await?.into_iter().map(|m| m.id).collect()) })
}

// Order and contents.

async fn appends_come_back_in_order(open: Open) -> Outcome {
    let store = open();
    let id = SessionId::from("order");
    let entries = session(9);
    for batch in entries.chunks(3) {
        store.append(&id, batch).await?;
    }
    store.append(&id, &[]).await?;
    ensure_eq!(store.load(&id).await?, entries, "three batches, loaded");
    Ok(())
}

async fn every_record_comes_back_unchanged(open: Open) -> Outcome {
    let store = open();
    let id = SessionId::from("records");
    let h = Entry::new(
        None,
        Record::Header {
            v: manifatura_core::RECORD_VERSION,
            agent: "agent".into(),
            lineage: Some(lineage(json!({
                "parent": "parent",
                "root": "root",
                "depth": 2,
                "origin": {"from": "tool", "call": "c1"},
                "turn": "t1",
            }))),
        },
    );
    let assistant = Message::new(
        Role::Assistant,
        vec![
            Content::text("Ünïcode ✓, \"quotes\", \\ and a\nnewline"),
            Content::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                input: json!({"path": "a.txt", "n": [1, 2.5, -3], "deep": {"null": null}}),
            },
        ],
    );
    let records = vec![
        Record::Message {
            message: Message::user("hi"),
        },
        Record::Message { message: assistant },
        Record::Message {
            message: Message::new(
                Role::Tool,
                vec![Content::ToolResult {
                    call_id: "c1".into(),
                    output: "a\u{0}b".into(),
                    is_error: true,
                    media: vec![Media::base64("image/png", "iVBORw0KGgo=")],
                }],
            ),
        },
        Record::ModelCall {
            call: ModelCall {
                model: "m".into(),
                usage: Usage::default(),
                timing: Timing::default(),
                stop: manifatura_core::StopReason::Length,
            },
        },
        Record::State {
            key: "k".into(),
            value: json!({"a": [true, false], "b": 0.1}),
        },
        Record::State {
            key: "k".into(),
            value: serde_json::Value::Null,
        },
        Record::Compaction {
            summary: "so far".into(),
            first_kept: "x".into(),
            tokens_before: 12_345,
            details: Some(json!({"files": ["a", "b"]})),
        },
        Record::Custom {
            kind: "app.large".into(),
            data: json!({"text": "x".repeat(1 << 20)}),
        },
        Record::Branch { leaf: None },
        Record::Branch {
            leaf: Some(h.id.clone()),
        },
        Record::Label {
            name: "名前".into(),
        },
        Record::ModelChange {
            model: Some("other".into()),
            reasoning: Some(EffortChoice::Default),
        },
    ];
    let mut entries = vec![h];
    for record in records {
        let parent = (!record.is_meta()).then(|| entries.last().unwrap().id.clone());
        entries.push(Entry::new(parent, record));
    }
    store.append(&id, &entries).await?;
    let loaded = store.load(&id).await?;
    ensure_eq!(loaded.len(), entries.len(), "the number of entries loaded");
    for (got, want) in loaded.iter().zip(&entries) {
        ensure!(
            got == want,
            "an entry came back changed:\n  got  {:.300}\n  want {:.300}",
            format!("{got:?}"),
            format!("{want:?}")
        );
    }
    Ok(())
}

async fn a_session_never_written_is_empty_and_not_listed(open: Open) -> Outcome {
    let store = open();
    let id = SessionId::from("never");
    ensure_eq!(
        store.load(&id).await?,
        Vec::<Entry>::new(),
        "load of a new session"
    );
    ensure!(
        !listed(&open).await?.contains(&id),
        "a session never written is listed"
    );
    Ok(())
}

async fn list_gives_every_session_with_its_agent_label_and_lineage(open: Open) -> Outcome {
    let store = open();
    let (a, b, child) = (
        SessionId::from("a"),
        SessionId::from("b"),
        SessionId::from("a.child"),
    );
    let mut first = session(1);
    first.push(label("First"));
    first.push(label("Renamed"));
    store.append(&a, &first).await?;
    store.append(&b, &session(1)).await?;
    let lineage = lineage(json!({
        "parent": "a",
        "root": "a",
        "depth": 1,
        "origin": {"from": "app"},
    }));
    let h = Entry::new(
        None,
        Record::Header {
            v: manifatura_core::RECORD_VERSION,
            agent: "helper".into(),
            lineage: Some(lineage.clone()),
        },
    );
    store.append(&child, &[h]).await?;

    let mut metas = store.list().await?;
    metas.sort_by(|x, y| x.id.cmp(&y.id));
    let got: Vec<_> = metas
        .iter()
        .map(|m| {
            (
                m.id.clone(),
                m.agent.clone(),
                m.label.clone(),
                m.lineage.clone(),
            )
        })
        .collect();
    ensure_eq!(
        got,
        vec![
            (
                a.clone(),
                Some("agent".into()),
                Some("Renamed".into()),
                None
            ),
            (child, Some("helper".into()), None, Some(lineage)),
            (b, Some("agent".into()), None, None),
        ],
        "the sessions listed: id, agent, label, lineage"
    );
    Ok(())
}

async fn a_store_opened_again_loads_what_was_appended(open: Open) -> Outcome {
    let id = SessionId::from("restart");
    let entries = session(4);
    let first = open();
    first.claim(&id).await?;
    first.append(&id, &entries[..3]).await?;
    first.release(&id).await;
    drop(first);

    let second = open();
    ensure_eq!(
        second.load(&id).await?,
        entries[..3].to_vec(),
        "after a restart"
    );
    second.claim(&id).await?;
    second.append(&id, &entries[3..]).await?;
    second.release(&id).await;
    ensure_eq!(
        second.load(&id).await?,
        entries,
        "appended after the restart"
    );
    ensure!(
        listed(&open).await?.contains(&id),
        "the session is not listed after a restart"
    );
    Ok(())
}

async fn sessions_are_kept_apart(open: Open) -> Outcome {
    let store = open();
    let (a, b) = (SessionId::from("apart-a"), SessionId::from("apart-b"));
    let (ea, eb) = (session(2), session(3));
    store.append(&a, &ea[..1]).await?;
    store.append(&b, &eb[..2]).await?;
    store.append(&a, &ea[1..]).await?;
    store.append(&b, &eb[2..]).await?;
    ensure_eq!(store.load(&a).await?, ea, "the first session");
    ensure_eq!(store.load(&b).await?, eb, "the second session");
    Ok(())
}

// Ids.

async fn every_path_safe_id_is_taken(open: Open) -> Outcome {
    let store = open();
    let ids = [
        SessionId::new(),
        SessionId::from("top.explore-0193abcd"),
        SessionId::from("A_b-9.c"),
        SessionId::from("x".repeat(100)),
    ];
    for id in &ids {
        ensure!(id.is_path_safe(), "{id} is meant to be path-safe");
        let entries = session(1);
        store
            .append(id, &entries)
            .await
            .map_err(|e| format!("append to {id:?}: {e}"))?;
        ensure_eq!(store.load(id).await?, entries, format!("load of {id:?}"));
    }
    let listed = listed(&open).await?;
    for id in &ids {
        ensure!(listed.contains(id), "{id:?} is not listed");
    }
    Ok(())
}

async fn an_unsafe_id_is_kept_apart_or_refused(open: Open) -> Outcome {
    let store = open();
    let near = [SessionId::from("escape"), SessionId::from("b")];
    for id in &near {
        store.append(id, &session(1)).await?;
    }
    let before: Vec<Vec<Entry>> = join_all(near.iter().map(|id| store.load(id)))
        .await
        .into_iter()
        .collect::<Result<_, _>>()?;
    for raw in ["../escape", "a/b", "", ".hidden", "a b", "ä"] {
        let id = SessionId::from(raw);
        let entries = session(1);
        if store.append(&id, &entries).await.is_ok() {
            ensure_eq!(
                store.load(&id).await?,
                entries,
                format!("load of {raw:?}, which the store took")
            );
        }
    }
    for (id, entries) in near.iter().zip(before) {
        ensure_eq!(
            store.load(id).await?,
            entries,
            format!("{id:?}, after writes to unsafe ids")
        );
    }
    Ok(())
}

// Claims.

async fn a_claim_is_undone_by_its_release(open: Open) -> Outcome {
    let store = open();
    let id = SessionId::from("claimed");
    store.claim(&id).await?;
    store.append(&id, &session(1)).await?;
    store.release(&id).await;
    // Claimed and released again, as a session reopened is.
    store.claim(&id).await?;
    store.release(&id).await;
    Ok(())
}

async fn claims_are_counted_and_another_handle_is_refused(open: Open) -> Outcome {
    let (first, second) = (open(), open());
    let id = SessionId::from("shared");
    first.claim(&id).await?;
    first.claim(&id).await?;
    first.release(&id).await;
    // One claim is still held.
    let err = second.claim(&id).await.err();
    ensure!(
        err.as_ref().is_some_and(StoreError::is_conflict),
        "another handle claimed a held session: {err:?}"
    );
    first.release(&id).await;
    second
        .claim(&id)
        .await
        .map_err(|e| format!("claim after the holder released it: {e}"))?;
    second.release(&id).await;
    Ok(())
}

// Concurrency.

async fn appends_to_different_sessions_at_once_all_land(open: Open) -> Outcome {
    let store = open();
    let sessions: Vec<(SessionId, Vec<Entry>)> = (0..8)
        .map(|i| (SessionId::from(format!("busy-{i}")), session(20)))
        .collect();
    let writes = sessions.iter().map(|(id, entries)| {
        let store = store.clone();
        async move {
            for entry in entries {
                store.append(id, std::slice::from_ref(entry)).await?;
            }
            Ok::<_, StoreError>(())
        }
    });
    for result in join_all(writes).await {
        result?;
    }
    for (id, entries) in &sessions {
        ensure_eq!(&store.load(id).await?, entries, format!("{id:?}"));
    }
    Ok(())
}

// Delete.

async fn a_deleted_session_is_gone(open: Open) -> Outcome {
    let store = open();
    let (gone, kept) = (SessionId::from("gone"), SessionId::from("kept"));
    store.append(&gone, &session(2)).await?;
    store.append(&kept, &session(1)).await?;
    ensure!(store.delete(&gone).await?, "delete of a session gave false");
    ensure_eq!(
        store.load(&gone).await?,
        Vec::<Entry>::new(),
        "load after delete"
    );
    let ids = listed(&open).await?;
    ensure!(!ids.contains(&gone), "a deleted session is listed");
    ensure!(ids.contains(&kept), "deleting one session took another");
    ensure!(!store.delete(&gone).await?, "a second delete gave true");
    Ok(())
}

async fn delete_is_refused(open: Open) -> Outcome {
    let store = open();
    let id = SessionId::from("kept");
    store.append(&id, &session(1)).await?;
    ensure!(
        store.delete(&id).await.is_err(),
        "a store that keeps sessions for good deleted one"
    );
    ensure_eq!(
        store.load(&id).await?.len(),
        2,
        "the session after a refused delete"
    );
    Ok(())
}
