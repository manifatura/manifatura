use std::path::{Path, PathBuf};
use std::sync::Arc;

use manifatura_core::{Agent, Env, Record, Role, Runtime, SessionId, Tool};
use manifatura_snapshots::{Change, Snapshots, before};
use manifatura_testing::ScriptedProvider;
use manifatura_tools::Local;
use serde_json::json;

struct Ws {
    root: PathBuf,
    dir: PathBuf,
    env: Arc<Local>,
    snapshots: Snapshots,
}

impl Ws {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("mf-snap-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("ws");
        std::fs::create_dir_all(&dir).unwrap();
        let env = Arc::new(Local::new(&dir).unwrap());
        let dir = std::fs::canonicalize(&dir).unwrap();
        Self {
            // Its parents do not exist yet, as an app's data directory may not.
            snapshots: Snapshots::new(root.join("data/app/snapshots.git")),
            root,
            dir,
            env,
        }
    }

    fn write(&self, path: &str, text: &str) {
        let p = self.dir.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.join(path)).ok()
    }
}

impl Drop for Ws {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restore_previewed_from_a_recovery_point_can_be_undone() {
    let ws = Ws::new("undo");
    ws.write("kept.txt", "same\n");
    ws.write("a.txt", "old\n");
    let env: &dyn Env = ws.env.as_ref();
    let earlier = ws.snapshots.take(env).await.unwrap();
    ws.write("a.txt", "new\n");
    ws.write("added.txt", "fresh\n");

    // The recovery point, and what restoring `earlier` will change, from it.
    let now = ws.snapshots.take(env).await.unwrap();
    let mut preview = ws.snapshots.diff(env, &now, &earlier).await.unwrap();
    preview.sort_by(|a, b| a.1.cmp(&b.1));
    assert_eq!(
        preview,
        [
            (Change::Modified, "a.txt".to_string()),
            (Change::Deleted, "added.txt".to_string()),
        ]
    );

    ws.snapshots.restore(env, &earlier).await.unwrap();
    assert_eq!(ws.read("a.txt").as_deref(), Some("old\n"));
    assert_eq!(ws.read("added.txt"), None);

    // Undoing the restore puts the files back as they were before it.
    ws.snapshots.restore(env, &now).await.unwrap();
    assert_eq!(ws.read("a.txt").as_deref(), Some("new\n"));
    assert_eq!(ws.read("added.txt").as_deref(), Some("fresh\n"));
    assert_eq!(ws.read("kept.txt").as_deref(), Some("same\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restore_undoes_changes_additions_and_deletions() {
    let ws = Ws::new("restore");
    ws.write(".gitignore", "target/\n");
    ws.write("src/a.rs", "fn a() {}\n");
    ws.write("gone.txt", "bye\n");
    ws.write("target/out", "built\n");
    ws.write(".git/HEAD", "ref: refs/heads/main\n");
    let env: &dyn Env = ws.env.as_ref();
    let tree = ws.snapshots.take(env).await.unwrap();

    ws.write("src/a.rs", "fn a() { changed(); }\n");
    ws.write("src/new.rs", "fn new() {}\n");
    std::fs::remove_file(ws.dir.join("gone.txt")).unwrap();
    ws.write("target/out", "rebuilt\n");
    ws.write(".git/HEAD", "ref: refs/heads/other\n");

    let mut changes = ws.snapshots.changes(env, &tree).await.unwrap();
    changes.sort_by(|a, b| a.1.cmp(&b.1));
    assert_eq!(
        changes,
        [
            (Change::Deleted, "gone.txt".to_string()),
            (Change::Modified, "src/a.rs".to_string()),
            (Change::Added, "src/new.rs".to_string()),
        ],
        "ignored files and the project's .git are not snapshotted"
    );

    let restored = ws.snapshots.restore(env, &tree).await.unwrap();
    assert_eq!(restored.removed, ["src/new.rs"]);
    assert_eq!(restored.restored.len(), 2);
    assert_eq!(ws.read("src/a.rs").as_deref(), Some("fn a() {}\n"));
    assert_eq!(ws.read("gone.txt").as_deref(), Some("bye\n"));
    assert_eq!(ws.read("src/new.rs"), None);
    assert_eq!(
        ws.read("target/out").as_deref(),
        Some("rebuilt\n"),
        "ignored: left alone"
    );
    assert_eq!(
        ws.read(".git/HEAD").as_deref(),
        Some("ref: refs/heads/other\n"),
        "the project's own .git"
    );
    assert!(ws.snapshots.changes(env, &tree).await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_reads_as_the_snapshot_has_it() {
    let ws = Ws::new("read");
    let bytes = b"caf\xe9\0\n";
    std::fs::write(ws.dir.join("it's.bin"), bytes).unwrap();
    let env: &dyn Env = ws.env.as_ref();
    let tree = ws.snapshots.take(env).await.unwrap();
    ws.write("it's.bin", "changed\n");
    ws.write("later.txt", "new\n");
    let read = ws.snapshots.read(env, &tree, "it's.bin").await.unwrap();
    assert_eq!(read, bytes);
    assert!(ws.snapshots.read(env, &tree, "later.txt").await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn each_turn_records_the_files_it_started_from() {
    let ws = Ws::new("hook");
    ws.write("notes.md", "first\n");
    let write = Tool::new("write", "Writes notes.md.").run_json(
        json!({"type": "object"}),
        |i, cx| async move {
            let text = i["text"].as_str().unwrap_or_default().to_string();
            cx.env()
                .write(Path::new("notes.md"), text.as_bytes())
                .await?;
            Ok("written")
        },
    );
    let p = ScriptedProvider::new()
        .call("write", json!({"text": "second\n"}))
        .text("done")
        .call("write", json!({"text": "third\n"}))
        .text("done");
    let rt = Runtime::builder()
        .provider(p)
        .env(ws.env.clone())
        .model("m")
        .build();
    let agent = Agent::new("t").tool(&write).hooks(ws.snapshots.hooks());
    let session = rt.session(&agent, SessionId::new());
    session.prompt("one").await.unwrap().wait().await.unwrap();
    session.prompt("two").await.unwrap().wait().await.unwrap();
    assert_eq!(ws.read("notes.md").as_deref(), Some("third\n"));

    let path = session.path().await.unwrap();
    let users: Vec<String> = path
        .iter()
        .filter(|e| matches!(&e.record, Record::Message { message } if message.role == Role::User))
        .map(|e| e.id.clone())
        .collect();
    assert_eq!(users.len(), 2);
    // Back to before "two": the second write is undone.
    let tree = before(&path, &users[1]).expect("a snapshot for the second turn");
    ws.snapshots.restore(ws.env.as_ref(), &tree).await.unwrap();
    assert_eq!(ws.read("notes.md").as_deref(), Some("second\n"));
    // And before "one".
    let tree = before(&path, &users[0]).unwrap();
    ws.snapshots.restore(ws.env.as_ref(), &tree).await.unwrap();
    assert_eq!(ws.read("notes.md").as_deref(), Some("first\n"));
    assert_eq!(before(&path, "no-such-entry"), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snapshots_taken_at_once_in_one_checkout_all_succeed() {
    let ws = Ws::new("concurrent");
    for i in 0..50 {
        ws.write(&format!("src/{i}.rs"), &format!("fn f{i}() {{}}\n"));
    }
    let env: Arc<dyn Env> = ws.env.clone();
    let first = ws.snapshots.take(env.as_ref()).await.unwrap();
    // Two apps, say, each with a session in this checkout: their snapshots and restores interleave.
    let mut tasks = Vec::new();
    for i in 0..8 {
        let (env, snapshots, first) = (env.clone(), ws.snapshots.clone(), first.clone());
        tasks.push(tokio::spawn(async move {
            for _ in 0..4 {
                if i == 0 {
                    snapshots.restore(env.as_ref(), &first).await?;
                } else {
                    snapshots.take(env.as_ref()).await?;
                }
            }
            std::io::Result::Ok(())
        }));
    }
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    // Nothing changed in the files: every snapshot since is the first.
    assert_eq!(ws.snapshots.take(env.as_ref()).await.unwrap(), first);
}
