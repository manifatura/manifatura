//! The command tools, with a record of the files each call changed, for the transcript.
//!
//! A command edits files without saying which, so rho compares a snapshot of the working directory from before the
//! call with one from after it, and keeps the diff as `apply_patch` keeps its own ([`KIND`]). The model sees only
//! the tool's own output. A command left running is looked at while a call waits on it, not between calls: what
//! changes then may be anyone's.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use manifatura::snapshots::{Change, Snapshots};
use manifatura::{Env, Tool, ToolCx, ToolHandler, ToolOutcome};
use serde_json::{Value, json};

use super::patch::{KIND, PatchFile, hunks};

/// How many of the files a command changed are kept with their diffs; a checkout may change thousands.
const FILES: usize = 20;

/// A longer file is named without its diff.
const FILE_BYTES: usize = 512 * 1024;

/// Two snapshots go with each command, so where one takes longer than this, rho stops taking them.
const SLOW: Duration = Duration::from_secs(1);

/// What commands change in the working directory.
#[derive(Clone)]
pub(crate) struct Changes(Arc<Inner>);

struct Inner {
    snapshots: Snapshots,
    window: Mutex<Window>,
    /// Held while the window opens, so a call that joins it waits for its snapshot.
    opening: tokio::sync::Mutex<()>,
    off: AtomicBool,
}

/// The calls running now. Calls that overlap share one: which of them changed a file can't be told.
#[derive(Default)]
struct Window {
    calls: usize,
    /// The working directory when the first of them started.
    before: Option<String>,
}

/// A call's part in the window, left when dropped: an aborted call never comes back to leave it.
struct Open<'a>(&'a Inner);

impl Drop for Open<'_> {
    fn drop(&mut self) {
        self.0.window.lock().unwrap().calls -= 1;
    }
}

impl Changes {
    pub(crate) fn new(snapshots: Snapshots) -> Self {
        Self(Arc::new(Inner {
            snapshots,
            window: Mutex::default(),
            opening: tokio::sync::Mutex::default(),
            off: AtomicBool::new(false),
        }))
    }

    /// `tool`, recording the files its calls changed.
    pub(crate) fn record(&self, tool: &Tool) -> Tool {
        let recorded = Tool::from_handler(
            tool.spec().clone(),
            Recorded {
                tool: tool.clone(),
                changes: self.clone(),
            },
        )
        .with_sequential(tool.is_sequential())
        .with_deferred(tool.is_deferred())
        .with_keep_results(tool.keeps_results());
        match tool.guideline() {
            Some(text) => recorded.with_guideline(text),
            None => recorded,
        }
    }
}

impl Inner {
    async fn take(&self, env: &dyn Env) -> Option<String> {
        if self.off.load(Ordering::Relaxed) {
            return None;
        }
        let started = Instant::now();
        let tree = self.snapshots.take(env).await.ok();
        if started.elapsed() > SLOW {
            self.off.store(true, Ordering::Relaxed);
        }
        tree
    }

    async fn open(&self, env: &dyn Env) -> Open<'_> {
        let _opening = self.opening.lock().await;
        let first = {
            let mut window = self.window.lock().unwrap();
            window.calls += 1;
            window.calls == 1
        };
        let open = Open(self);
        if first {
            let before = self.take(env).await;
            self.window.lock().unwrap().before = before;
        }
        open
    }

    /// The tree to compare with, when this is the last call of the window.
    fn close(&self, open: Open<'_>) -> Option<String> {
        drop(open);
        let mut window = self.window.lock().unwrap();
        (window.calls == 0).then(|| window.before.take()).flatten()
    }

    /// The files that differ from `before`, with their diffs, and how many more there are.
    async fn since(&self, env: &dyn Env, before: &str) -> Option<(Vec<PatchFile>, usize)> {
        let after = self.take(env).await?;
        if after == before {
            return None;
        }
        let changed = self.snapshots.diff(env, before, &after).await.ok()?;
        let more = changed.len().saturating_sub(FILES);
        let mut files = Vec::new();
        for (change, path) in changed.into_iter().take(FILES) {
            let old = match change {
                Change::Added => Some(String::new()),
                _ => self.text(env, before, &path).await,
            };
            let new = match change {
                Change::Deleted => Some(String::new()),
                _ => self.text(env, &after, &path).await,
            };
            files.push(PatchFile {
                path,
                moved_to: None,
                single_side: change != Change::Modified,
                hunks: match (old, new) {
                    (Some(old), Some(new)) => hunks(&old, &new),
                    _ => Vec::new(),
                },
            });
        }
        (!files.is_empty()).then_some((files, more))
    }

    /// A file's text in the snapshot `tree`, unless it is too long or not text.
    async fn text(&self, env: &dyn Env, tree: &str, path: &str) -> Option<String> {
        let bytes = self.snapshots.read(env, tree, path).await.ok()?;
        (bytes.len() <= FILE_BYTES)
            .then(|| String::from_utf8(bytes).ok())
            .flatten()
    }
}

struct Recorded {
    tool: Tool,
    changes: Changes,
}

#[manifatura::async_trait]
impl ToolHandler for Recorded {
    async fn call(&self, input: Value, cx: ToolCx) -> ToolOutcome {
        let env = cx.env().clone();
        let changes = &self.changes.0;
        let open = changes.open(env.as_ref()).await;
        let result = self.tool.call(input, cx.clone()).await;
        if let Some(before) = changes.close(open)
            && let Some((files, more)) = changes.since(env.as_ref(), &before).await
        {
            cx.custom(
                KIND,
                json!({ "call_id": cx.call_id(), "files": files, "more": more }),
            );
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifatura::tools::Local;
    use manifatura::tools::exec::Exec;

    struct Dir(std::path::PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A working directory with two files, its command tool recording what it changes, and its env.
    fn workspace(name: &str) -> (Dir, Tool, Arc<dyn Env>) {
        let root = std::env::temp_dir().join(format!("rho-{name}-{}", manifatura::new_id()));
        let work = root.join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(work.join("gone.txt"), "bye\n").unwrap();
        let changes = Changes::new(Snapshots::new(root.join("snapshots.git")));
        let tool = changes.record(&Exec::new().tools()[0]);
        let env: Arc<dyn Env> = Arc::new(Local::new(&work).unwrap());
        (Dir(root), tool, env)
    }

    async fn run(tool: &Tool, env: &Arc<dyn Env>, id: &str, cmd: &str) -> Vec<Value> {
        let cx = ToolCx::detached(id).with_env(env.clone());
        tool.call(json!({ "cmd": cmd }), cx.clone()).await.unwrap();
        cx.custom_records()
            .into_iter()
            .map(|(kind, data)| {
                assert_eq!(kind, KIND);
                data
            })
            .collect()
    }

    #[tokio::test]
    async fn a_command_records_the_files_it_changed() {
        let (_dir, tool, env) = workspace("command-edits");
        assert_eq!(tool.spec(), Exec::new().tools()[0].spec());
        assert!(run(&tool, &env, "look", "cat a.txt").await.is_empty());
        let records = run(
            &tool,
            &env,
            "edit",
            "printf 'one\\n2\\nthree\\n' > a.txt; rm gone.txt; printf 'hi\\n' > new.txt; exit 3",
        )
        .await;
        let [record] = records.as_slice() else {
            panic!("{records:?}")
        };
        assert_eq!(record["call_id"], "edit");
        assert_eq!(record["more"], 0);
        let lines: Vec<_> = record["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|file| {
                (
                    file["path"].as_str().unwrap(),
                    file["hunks"][0]["lines"].clone(),
                )
            })
            .collect();
        assert_eq!(
            lines,
            [
                ("a.txt", json!([" one", "-two", "+2", " three"])),
                ("gone.txt", json!(["-bye"])),
                ("new.txt", json!(["+hi"])),
            ]
        );
    }

    #[tokio::test]
    async fn calls_at_once_share_one_record_and_an_aborted_one_leaves_the_window() {
        let (_dir, tool, env) = workspace("command-window");
        let (long, short) = tokio::join!(
            run(&tool, &env, "long", "sleep 1; echo x > long.txt"),
            run(&tool, &env, "short", "echo y > short.txt"),
        );
        assert!(short.is_empty(), "{short:?}");
        assert_eq!(long[0]["files"].as_array().unwrap().len(), 2, "{long:?}");

        let aborted = tokio::time::timeout(
            Duration::from_millis(400),
            run(&tool, &env, "aborted", "sleep 5"),
        );
        assert!(aborted.await.is_err());
        let next = run(&tool, &env, "next", "echo z > next.txt").await;
        assert_eq!(next[0]["files"][0]["path"], "next.txt", "{next:?}");
    }

    #[tokio::test]
    async fn a_change_to_many_files_keeps_the_first_and_counts_the_rest() {
        let (_dir, tool, env) = workspace("command-many");
        let records = run(
            &tool,
            &env,
            "many",
            "for i in $(seq 10 34); do echo $i > f$i; done; head -c 600000 /dev/zero > big",
        )
        .await;
        let files = records[0]["files"].as_array().unwrap();
        assert_eq!(files.len(), FILES);
        assert_eq!(records[0]["more"], 6);
        assert_eq!(files[0]["path"], "big");
        assert_eq!(files[0]["hunks"], json!([]), "too long to show");
    }
}
