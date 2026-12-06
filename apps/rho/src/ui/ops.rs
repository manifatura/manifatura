//! Work on a session that takes a while, run outside the event loop: each operation reports what it did, step by
//! step, and the screen applies the report when it arrives.

use std::sync::Arc;

use manifatura::snapshots::{Restored, Snapshots};
use manifatura::{Entry, Env, Record, Session};
use serde_json::{Value, json};

use super::rewind::{Point, Restore};

/// What an operation needs from the session, owned so it can run on its own task.
#[derive(Clone)]
pub(crate) struct Handles {
    pub(crate) session: Session,
    pub(crate) snapshots: Snapshots,
    pub(crate) env: Arc<dyn Env>,
}

/// Where to go: the conversation to an entry, the files to a snapshot, or both.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Target {
    /// The entry the conversation continues from (`Some(None)` starts it over); `None` leaves it as it is.
    pub(crate) leaf: Option<Option<String>>,
    /// The snapshot the files go back to; `None` leaves them as they are.
    pub(crate) tree: Option<String>,
}

impl Target {
    /// Before `point`, as `restore` asks; `None` when it asks for files the message has no snapshot of.
    pub(crate) fn before(point: &Point, restore: Restore) -> Option<Self> {
        let tree = match restore {
            Restore::Conversation => None,
            Restore::Both | Restore::Code => Some(point.tree.clone()?),
        };
        let leaf = (restore != Restore::Code).then(|| point.parent.clone());
        Some(Self { leaf, tree })
    }
}

impl Target {
    /// As a rewind record keeps it: `leaf` absent leaves the conversation, `null` starts it over.
    fn to_json(&self) -> Value {
        let mut out = json!({});
        if let Some(leaf) = &self.leaf {
            out["leaf"] = json!(leaf);
        }
        if let Some(tree) = &self.tree {
            out["tree"] = json!(tree);
        }
        out
    }

    fn from_json(value: &Value) -> Option<Self> {
        let leaf = match value.get("leaf") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(Value::String(id)) => Some(Some(id.clone())),
            Some(_) => return None,
        };
        let tree = match value.get("tree") {
            None => None,
            Some(Value::String(tree)) => Some(tree.clone()),
            Some(_) => return None,
        };
        Some(Self { leaf, tree })
    }
}

/// The kind of the custom record a rewind writes before it changes anything: where it goes and where everything
/// was, so a rho that stopped partway through can put it back after a restart.
pub(crate) const KIND: &str = "rho.rewind";

/// The last rewind a session recorded.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Last {
    /// Where everything was before it.
    pub(crate) undo: Target,
    /// Where it went.
    pub(crate) target: Target,
    /// Whether the conversation moved after it was recorded.
    branched: bool,
    /// Whether anything joined the conversation after it.
    moved_on: bool,
    /// Whether a message was sent after it, which ends its undo.
    pub(crate) sent_after: bool,
}

/// The last rewind recorded in `entries`, in the order they were written: an undo can leave it off the current
/// branch.
pub(crate) fn last(entries: &[Entry]) -> Option<Last> {
    let at = entries
        .iter()
        .rposition(|e| matches!(&e.record, Record::Custom { kind, .. } if kind == KIND))?;
    let Record::Custom { data, .. } = &entries[at].record else {
        return None;
    };
    let after = &entries[at + 1..];
    Some(Last {
        undo: Target::from_json(&data["undo"])?,
        target: Target::from_json(&data["target"])?,
        branched: after
            .iter()
            .any(|e| matches!(e.record, Record::Branch { .. })),
        moved_on: after.iter().any(|e| !e.record.is_meta()),
        sent_after: after.iter().any(|e| {
            matches!(&e.record, Record::Message { message } if message.role == manifatura::Role::User)
        }),
    })
}

/// Whether `last` stopped before it was done. A rewind of the conversation is done once it branched, as it does
/// last; one of the files alone, when nothing came after it, once the files are as it left them.
pub(crate) async fn unfinished(snapshots: &Snapshots, env: &dyn Env, last: &Last) -> bool {
    if last.target.leaf.is_some() {
        return !last.branched;
    }
    match &last.target.tree {
        Some(tree) if !last.moved_on => snapshots
            .changes(env, tree)
            .await
            .is_ok_and(|changes| !changes.is_empty()),
        _ => false,
    }
}

/// What a rewind did.
#[derive(Debug, Default)]
pub(crate) struct Report {
    /// The files put back, once they were.
    pub(crate) files: Option<Restored>,
    /// Whether the conversation moved.
    pub(crate) branched: bool,
    /// What stopped it, at the step it stopped.
    pub(crate) error: Option<String>,
    /// Where everything was before, to go back to; `None` when nothing changed.
    pub(crate) undo: Option<Target>,
}

/// Goes to `target`: notes where the session and files are first, then puts the files back, then moves the
/// conversation. It stops at the first step that fails; the report says what was done, and how to undo it.
pub(crate) async fn rewind(handles: &Handles, target: &Target) -> Report {
    let mut report = Report::default();
    // The recovery point, taken before anything changes.
    let mut undo = Target::default();
    if target.leaf.is_some() {
        match handles.session.path().await {
            Ok(path) => undo.leaf = Some(path.last().map(|e| e.id.clone())),
            Err(error) => {
                report.error = Some(format!("could not read the conversation: {error}"));
                return report;
            }
        }
    }
    if target.tree.is_some() {
        match handles.snapshots.take(&*handles.env).await {
            Ok(tree) => undo.tree = Some(tree),
            Err(error) => {
                report.error = Some(format!("could not snapshot the files first: {error}"));
                return report;
            }
        }
    }
    // Recorded before anything changes, so a rho that stops partway can put it back after a restart.
    let record = json!({ "undo": undo.to_json(), "target": target.to_json() });
    if let Err(error) = handles.session.append_custom(KIND, record).await {
        report.error = Some(format!("could not record the rewind first: {error}"));
        return report;
    }
    // From here something may change: undo is offered even when a step fails.
    report.undo = Some(undo);
    if let Some(tree) = &target.tree {
        match handles.snapshots.restore(&*handles.env, tree).await {
            Ok(restored) => report.files = Some(restored),
            Err(error) => {
                report.error = Some(format!("could not restore the files: {error}"));
                return report;
            }
        }
    }
    if let Some(leaf) = &target.leaf {
        match handles.session.branch(leaf.clone()).await {
            Ok(()) => report.branched = true,
            Err(error) => {
                report.error = Some(format!("could not rewind the conversation: {error}"));
            }
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use manifatura::testing::ScriptedProvider;
    use manifatura::tools::Local;
    use manifatura::{Agent, Runtime, SessionId, Store};

    use super::*;

    struct Ws {
        root: PathBuf,
        dir: PathBuf,
        store: Arc<dyn Store>,
        handles: Handles,
    }

    impl Ws {
        /// A workspace with one file, written "one", "two" and "three": the session's two turns start after the
        /// first two writes, each taking a snapshot.
        async fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("rho-ops-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let dir = root.join("ws");
            std::fs::create_dir_all(&dir).unwrap();
            let dir = std::fs::canonicalize(&dir).unwrap();
            let env: Arc<dyn Env> = Arc::new(Local::new(&dir).unwrap());
            let snapshots = Snapshots::new(root.join("snapshots.git"));
            let store: Arc<dyn Store> =
                Arc::new(manifatura::store::JsonlStore::new(root.join("sessions")).unwrap());
            let session = runtime(&store, &dir).session(&agent(&snapshots), SessionId::from("s"));
            let ws = Self {
                root,
                dir,
                store,
                handles: Handles {
                    session,
                    snapshots,
                    env,
                },
            };
            for text in ["one", "two"] {
                ws.write(text);
                ws.handles
                    .session
                    .prompt(text)
                    .await
                    .unwrap()
                    .wait()
                    .await
                    .unwrap();
            }
            ws.write("three");
            ws
        }

        fn write(&self, text: &str) {
            std::fs::write(self.dir.join("f.txt"), text).unwrap();
        }

        fn read(&self) -> String {
            std::fs::read_to_string(self.dir.join("f.txt")).unwrap()
        }

        /// The point before the second message.
        async fn second(&self) -> Point {
            let points = super::super::rewind::rewind_points(&self.handles.session)
                .await
                .unwrap();
            points.into_iter().next().unwrap()
        }

        /// The conversation, read again from the store as a new process would.
        async fn reopened(&self) -> Vec<String> {
            let session = runtime(&self.store, &self.dir)
                .session(&agent(&self.handles.snapshots), SessionId::from("s"));
            session
                .history()
                .await
                .unwrap()
                .iter()
                .map(|m| m.text())
                .collect()
        }

        /// rho started again on the session: a new runtime reading it from the store, and the last rewind it
        /// recorded, with whether it stopped partway.
        async fn restart(&mut self) -> (Last, bool) {
            let session = runtime(&self.store, &self.dir)
                .session(&agent(&self.handles.snapshots), SessionId::from("s"));
            self.handles.session = session;
            let entries = self.handles.session.entries().await.unwrap();
            let last = last(&entries).expect("a rewind was recorded");
            let unfinished =
                unfinished(&self.handles.snapshots, self.handles.env.as_ref(), &last).await;
            (last, unfinished)
        }

        async fn texts(&self) -> Vec<String> {
            self.handles
                .session
                .history()
                .await
                .unwrap()
                .iter()
                .map(|m| m.text())
                .collect()
        }
    }

    impl Drop for Ws {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn agent(snapshots: &Snapshots) -> Agent {
        Agent::new("test").model("test").hooks(snapshots.hooks())
    }

    fn runtime(store: &Arc<dyn Store>, dir: &std::path::Path) -> Runtime {
        let provider = ScriptedProvider::new().text("ok one").text("ok two");
        Runtime::builder()
            .provider(provider)
            .store(store.clone())
            .env(Local::new(dir).unwrap())
            .build()
    }

    #[tokio::test]
    async fn each_kind_of_rewind_holds_after_reopening() {
        for (name, restore, file, texts) in [
            ("both", Restore::Both, "two", vec!["one", "ok one"]),
            (
                "conversation",
                Restore::Conversation,
                "three",
                vec!["one", "ok one"],
            ),
            (
                "code",
                Restore::Code,
                "two",
                vec!["one", "ok one", "two", "ok two"],
            ),
        ] {
            let ws = Ws::new(name).await;
            let point = ws.second().await;
            assert!(point.tree.is_some(), "{name}: the turn took a snapshot");
            let target = Target::before(&point, restore).unwrap();
            let report = rewind(&ws.handles, &target).await;
            assert_eq!(report.error, None, "{name}");
            assert_eq!(report.branched, restore != Restore::Code, "{name}");
            assert_eq!(
                report.files.is_some(),
                restore != Restore::Conversation,
                "{name}"
            );
            assert_eq!(ws.read(), file, "{name}");
            assert_eq!(ws.texts().await, texts, "{name}");
            assert_eq!(ws.reopened().await, texts, "{name}: after reopening");
        }
    }

    #[tokio::test]
    async fn undo_puts_back_the_files_and_the_conversation() {
        let ws = Ws::new("undo").await;
        let target = Target::before(&ws.second().await, Restore::Both).unwrap();
        let report = rewind(&ws.handles, &target).await;
        assert_eq!(report.error, None);
        assert_eq!(ws.read(), "two");

        let undone = rewind(&ws.handles, &report.undo.unwrap()).await;
        assert_eq!(undone.error, None);
        assert_eq!(ws.read(), "three");
        assert_eq!(ws.texts().await, ["one", "ok one", "two", "ok two"]);
        // Undoing is a rewind too: it can be undone.
        assert!(undone.undo.is_some());
    }

    #[tokio::test]
    async fn a_failed_restore_reports_it_and_can_be_undone() {
        let ws = Ws::new("restore-fails").await;
        let target = Target {
            leaf: Some(None),
            tree: Some("0000000000000000000000000000000000000000".into()),
        };
        let report = rewind(&ws.handles, &target).await;
        let error = report.error.as_deref().unwrap();
        assert!(error.starts_with("could not restore the files"), "{error}");
        assert!(!report.branched, "it stops at the step that failed");
        assert_eq!(ws.texts().await, ["one", "ok one", "two", "ok two"]);

        let undone = rewind(&ws.handles, &report.undo.unwrap()).await;
        assert_eq!(undone.error, None);
        assert_eq!(ws.read(), "three");
    }

    #[tokio::test]
    async fn a_failed_branch_reports_the_files_done_and_can_be_undone() {
        let ws = Ws::new("branch-fails").await;
        let point = ws.second().await;
        let target = Target {
            leaf: Some(Some("no-such-entry".into())),
            tree: point.tree.clone(),
        };
        let report = rewind(&ws.handles, &target).await;
        let error = report.error.as_deref().unwrap();
        assert!(
            error.starts_with("could not rewind the conversation"),
            "{error}"
        );
        assert!(report.files.is_some(), "the files were restored first");
        assert!(!report.branched);
        assert_eq!(ws.read(), "two");

        let undone = rewind(&ws.handles, &report.undo.unwrap()).await;
        assert_eq!(undone.error, None);
        assert_eq!(ws.read(), "three");
        assert_eq!(ws.texts().await, ["one", "ok one", "two", "ok two"]);
    }

    #[tokio::test]
    async fn a_rewind_stopped_before_the_conversation_moved_is_undone_after_a_restart() {
        let mut ws = Ws::new("restart-branch").await;
        let point = ws.second().await;
        // It stops after the files went back, as a rho closed then would.
        let target = Target {
            leaf: Some(Some("no-such-entry".into())),
            tree: point.tree.clone(),
        };
        let report = rewind(&ws.handles, &target).await;
        assert!(report.error.is_some() && report.files.is_some());
        assert_eq!(ws.read(), "two");

        let (last, unfinished) = ws.restart().await;
        assert!(unfinished);
        assert_eq!(last.target, target);
        assert_eq!(Some(&last.undo), report.undo.as_ref());
        let undone = rewind(&ws.handles, &last.undo).await;
        assert_eq!(undone.error, None);
        assert_eq!(ws.read(), "three");
        assert_eq!(ws.texts().await, ["one", "ok one", "two", "ok two"]);
        assert_eq!(ws.reopened().await, ["one", "ok one", "two", "ok two"]);

        // The undo is the last rewind now, and it finished.
        let (last, unfinished) = ws.restart().await;
        assert!(!unfinished);
        assert_eq!(last.target, report.undo.unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_rewind_stopped_partway_through_the_files_is_undone_after_a_restart() {
        use std::os::unix::fs::PermissionsExt;
        let mut ws = Ws::new("restart-files").await;
        // A file new since the snapshot, in a directory nothing can be removed from: the restore writes `f.txt`
        // back, then stops at removing it.
        let locked = ws.dir.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("new.txt"), "new").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let target = Target::before(&ws.second().await, Restore::Both).unwrap();
        let report = rewind(&ws.handles, &target).await;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let error = report.error.as_deref().unwrap();
        assert!(error.starts_with("could not restore the files"), "{error}");
        assert_eq!(ws.read(), "two", "some files changed");

        let (last, unfinished) = ws.restart().await;
        assert!(unfinished);
        let undone = rewind(&ws.handles, &last.undo).await;
        assert_eq!(undone.error, None);
        assert_eq!(ws.read(), "three");
        assert_eq!(
            std::fs::read_to_string(locked.join("new.txt")).unwrap(),
            "new"
        );
        assert_eq!(ws.texts().await, ["one", "ok one", "two", "ok two"]);
    }

    #[tokio::test]
    async fn a_finished_rewind_can_still_be_undone_after_a_restart() {
        for (name, restore) in [("done-both", Restore::Both), ("done-code", Restore::Code)] {
            let mut ws = Ws::new(name).await;
            let target = Target::before(&ws.second().await, restore).unwrap();
            let report = rewind(&ws.handles, &target).await;
            assert_eq!(report.error, None, "{name}");

            let (last, unfinished) = ws.restart().await;
            assert!(!unfinished && !last.sent_after, "{name}");
            let undone = rewind(&ws.handles, &last.undo).await;
            assert_eq!(undone.error, None, "{name}");
            assert_eq!(ws.read(), "three", "{name}");
            assert_eq!(
                ws.texts().await,
                ["one", "ok one", "two", "ok two"],
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn a_message_sent_after_a_rewind_is_seen_after_a_restart() {
        let mut ws = Ws::new("sent-after").await;
        let target = Target::before(&ws.second().await, Restore::Both).unwrap();
        assert_eq!(rewind(&ws.handles, &target).await.error, None);
        // Whether the model answers or not: the message is sent.
        let turn = ws.handles.session.prompt("again").await.unwrap();
        let _ = turn.wait().await;
        let (last, _) = ws.restart().await;
        assert!(last.sent_after);
    }

    #[tokio::test]
    async fn a_rewind_of_the_files_alone_that_stopped_is_told_by_the_files() {
        let mut ws = Ws::new("code-stopped").await;
        let target = Target::before(&ws.second().await, Restore::Code).unwrap();
        rewind(&ws.handles, &target).await;
        // The files as they were before it, as if it never got to them.
        ws.write("three");
        let (_, unfinished) = ws.restart().await;
        assert!(unfinished);
    }

    #[test]
    fn a_target_keeps_whether_the_conversation_starts_over() {
        for target in [
            Target::default(),
            Target {
                leaf: Some(None),
                tree: None,
            },
            Target {
                leaf: Some(Some("e".into())),
                tree: Some("t".into()),
            },
        ] {
            assert_eq!(Target::from_json(&target.to_json()), Some(target));
        }
    }

    #[test]
    fn a_target_needs_a_snapshot_only_for_the_files() {
        let point = Point {
            id: "m".into(),
            parent: Some("p".into()),
            text: "hi".into(),
            tree: None,
        };
        assert_eq!(Target::before(&point, Restore::Code), None);
        assert_eq!(
            Target::before(&point, Restore::Conversation),
            Some(Target {
                leaf: Some(Some("p".into())),
                tree: None
            })
        );
    }
}
