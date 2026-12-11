//! `apply_patch` with a record of what it changed, for the transcript.
//!
//! The wrapper reads the files a patch names before and after the edit and keeps the diff as a custom record
//! ([`KIND`]) beside the tool result. The model sees only the tool's own output.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use manifatura::tools::PATCH_GRAMMAR;
use manifatura::{
    Env, Grammar, TEXT_INPUT, Tool, ToolCx, ToolHandler, ToolOutcome, ToolSpec, async_trait,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use similar::{Algorithm, ChangeTag, capture_diff_deadline, group_diff_ops};

/// The kind of the custom record a patch's diff is kept in: `{"call_id": "…", "files": [PatchFile]}`.
pub(crate) const KIND: &str = "rho.patch";

/// How long one file's diff may take before it settles for a coarser one.
const DIFF_DEADLINE: Duration = Duration::from_millis(150);

/// One file a patch changed, from its text before and after.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct PatchFile {
    /// The path as the patch names it.
    pub(crate) path: String,
    /// Where it moved to, for a rename.
    pub(crate) moved_to: Option<String>,
    /// Whether only one side exists: an added or deleted file.
    pub(crate) single_side: bool,
    /// Changes with three lines of context, split where more than six lines are unchanged.
    pub(crate) hunks: Vec<PatchHunk>,
}

/// A unified hunk; one read from an old patch input has context but no line numbers.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct PatchHunk {
    /// First old line (one-based).
    pub(crate) old: Option<usize>,
    /// First new line (one-based).
    pub(crate) new: Option<usize>,
    /// Context, additions and removals with their unified diff prefixes.
    pub(crate) lines: Vec<String>,
}

/// manifatura's `apply_patch`, recording each edited file's diff as a [`KIND`] record when it succeeds.
pub(crate) fn apply_patch() -> Tool {
    let inner = manifatura::tools::apply_patch();
    let spec = ToolSpec::text(
        inner.name(),
        inner.spec().description.clone(),
        Some(Grammar::lark(PATCH_GRAMMAR)),
    );
    let guideline = inner.guideline().map(str::to_owned);
    let tool = Tool::from_handler(spec, Patch(inner)).with_sequential(true);
    match guideline {
        Some(guideline) => tool.with_guideline(guideline),
        None => tool,
    }
}

/// Runs manifatura's `apply_patch`, passing on what it did, failures included.
struct Patch(Tool);

#[async_trait]
impl ToolHandler for Patch {
    async fn call(&self, input: Value, cx: ToolCx) -> ToolOutcome {
        let text = match &input {
            Value::String(text) => text.clone(),
            Value::Object(o) => o
                .get(TEXT_INPUT)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            _ => String::new(),
        };
        run(&self.0, &text, input, cx).await
    }
}

async fn run(inner: &Tool, text: &str, input: Value, cx: ToolCx) -> ToolOutcome {
    let targets = targets(text);
    let env = cx.env().clone();
    let before = read_all(env.as_ref(), targets.iter().map(|t| t.path.as_str())).await;
    let result = inner.call(input, cx.clone()).await;
    if !matches!(&result, Ok(r) if !r.is_error) {
        return result;
    }
    let after = read_all(
        env.as_ref(),
        targets
            .iter()
            .map(|t| t.moved_to.as_deref().unwrap_or(&t.path)),
    )
    .await;
    if let Some(files) = cards(&targets, &before, &after) {
        cx.custom(KIND, json!({ "call_id": cx.call_id(), "files": files }));
    }
    result
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    Add,
    Delete,
    Update,
}

/// A file a patch names, in the order it names them; a file named twice is listed once.
#[derive(Debug, PartialEq)]
struct Target {
    op: Op,
    path: String,
    moved_to: Option<String>,
}

fn targets(patch: &str) -> Vec<Target> {
    let mut targets: Vec<Target> = Vec::new();
    for line in patch.lines().map(str::trim_end) {
        let header = [
            ("*** Add File: ", Op::Add),
            ("*** Delete File: ", Op::Delete),
            ("*** Update File: ", Op::Update),
        ]
        .into_iter()
        .find_map(|(prefix, op)| line.strip_prefix(prefix).map(|path| (op, path)));
        if let Some((op, path)) = header {
            if !targets.iter().any(|t| t.path == path) {
                targets.push(Target {
                    op,
                    path: path.to_owned(),
                    moved_to: None,
                });
            }
        } else if let Some(to) = line.strip_prefix("*** Move to: ")
            && let Some(last) = targets.last_mut()
            && last.op == Op::Update
        {
            last.moved_to = Some(to.to_owned());
        }
    }
    targets
}

/// Each path's text, `None` when it does not exist or is not UTF-8.
async fn read_all<'a>(
    env: &dyn Env,
    paths: impl Iterator<Item = &'a str>,
) -> BTreeMap<String, Option<String>> {
    let mut texts = BTreeMap::new();
    for path in paths {
        let resolved = manifatura::tools::resolve(env, path);
        let text = env
            .read(&resolved)
            .await
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok());
        texts.insert(path.to_owned(), text);
    }
    texts
}

/// A card per target, or `None` when a file the edit should have left could not be read: the transcript
/// then shows the patch as requested.
fn cards(
    targets: &[Target],
    before: &BTreeMap<String, Option<String>>,
    after: &BTreeMap<String, Option<String>>,
) -> Option<Vec<PatchFile>> {
    targets
        .iter()
        .map(|target| {
            let old = before.get(&target.path).cloned().flatten();
            let destination = target.moved_to.as_deref().unwrap_or(&target.path);
            let new = after.get(destination).cloned().flatten();
            let (old, new, single_side) = match target.op {
                Op::Add => (old.clone().unwrap_or_default(), new?, old.is_none()),
                Op::Delete => (old?, String::new(), true),
                Op::Update => (old?, new?, false),
            };
            Some(PatchFile {
                path: target.path.clone(),
                moved_to: target.moved_to.clone(),
                single_side,
                hunks: hunks(&old, &new),
            })
        })
        .collect()
}

fn hunks(old: &str, new: &str) -> Vec<PatchHunk> {
    let old: Vec<&str> = old.lines().collect();
    let new: Vec<&str> = new.lines().collect();
    let ops = capture_diff_deadline(
        Algorithm::Myers,
        &old,
        0..old.len(),
        &new,
        0..new.len(),
        Some(Instant::now() + DIFF_DEADLINE),
    );
    group_diff_ops(ops, 3)
        .into_iter()
        .map(|group| PatchHunk {
            old: Some(group[0].old_range().start + 1),
            new: Some(group[0].new_range().start + 1),
            lines: group
                .iter()
                .flat_map(|op| op.iter_changes(&old, &new))
                .map(|change| {
                    let prefix = match change.tag() {
                        ChangeTag::Equal => ' ',
                        ChangeTag::Insert => '+',
                        ChangeTag::Delete => '-',
                    };
                    format!("{prefix}{}", change.value())
                })
                .collect(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(pairs: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<String>> {
        pairs
            .iter()
            .map(|(path, text)| (path.to_string(), text.map(str::to_owned)))
            .collect()
    }

    #[test]
    fn targets_follow_the_patch_and_keep_moves_with_their_update() {
        let patch = "*** Begin Patch\n*** Add File: new.rs\n+fn f() {}\n*** Update File: a.rs\n*** Move to: b.rs\n@@\n-x\n+y\n*** Delete File: old.rs\n*** Update File: a.rs\n@@\n-y\n+z\n*** End Patch";
        assert_eq!(
            targets(patch),
            [
                Target {
                    op: Op::Add,
                    path: "new.rs".into(),
                    moved_to: None
                },
                Target {
                    op: Op::Update,
                    path: "a.rs".into(),
                    moved_to: Some("b.rs".into())
                },
                Target {
                    op: Op::Delete,
                    path: "old.rs".into(),
                    moved_to: None
                },
            ]
        );
    }

    #[test]
    fn cards_number_hunks_from_the_files_as_they_were_and_are() {
        let old = (1..=20).map(|n| format!("{n}\n")).collect::<String>();
        let new = old.replace("15\n", "fifteen\n");
        let targets =
            targets("*** Update File: n.txt\n*** Add File: a.txt\n*** Delete File: d.txt");
        let before = texts(&[
            ("n.txt", Some(&old)),
            ("a.txt", None),
            ("d.txt", Some("gone\n")),
        ]);
        let after = texts(&[
            ("n.txt", Some(&new)),
            ("a.txt", Some("hi\n")),
            ("d.txt", None),
        ]);
        let files = cards(&targets, &before, &after).unwrap();
        assert_eq!(files[0].hunks.len(), 1);
        assert_eq!(files[0].hunks[0].old, Some(12));
        assert_eq!(
            files[0].hunks[0].lines,
            [" 12", " 13", " 14", "-15", "+fifteen", " 16", " 17", " 18"]
        );
        assert!(files[1].single_side);
        assert_eq!(files[1].hunks[0].lines, ["+hi"]);
        assert!(files[2].single_side);
        assert_eq!(files[2].hunks[0].lines, ["-gone"]);
    }

    #[test]
    fn an_unreadable_file_leaves_the_patch_as_requested() {
        let targets = targets("*** Update File: bin");
        let before = texts(&[("bin", None)]);
        let after = texts(&[("bin", Some("x\n"))]);
        assert_eq!(cards(&targets, &before, &after), None);
    }

    #[tokio::test]
    async fn the_wrapper_edits_like_apply_patch() {
        let dir = std::env::temp_dir().join(format!("rho-patch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f.txt"), "a\nb\n").unwrap();
        let env: std::sync::Arc<dyn Env> =
            std::sync::Arc::new(manifatura::tools::Local::new(&dir).unwrap());
        let tool = apply_patch();
        assert_eq!(tool.spec(), manifatura::tools::apply_patch().spec());
        assert!(tool.is_sequential());
        let result = tool
            .call(
                Value::String(
                    "*** Begin Patch\n*** Update File: f.txt\n@@\n a\n-b\n+c\n*** End Patch".into(),
                ),
                ToolCx::detached("p").with_env(env),
            )
            .await;
        let result = result.unwrap();
        assert!(!result.is_error, "{}", result.output);
        assert_eq!(
            std::fs::read_to_string(dir.join("f.txt")).unwrap(),
            "a\nc\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_session_emits_and_saves_the_diff_before_the_result() {
        use manifatura::testing::ScriptedProvider;
        use manifatura::{Agent, Event, MemoryStore, Record, Runtime, SessionId, Store};
        let dir = std::env::temp_dir().join(format!("rho-patch-session-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f.txt"), "a\nb\n").unwrap();
        let patch = "*** Begin Patch\n*** Update File: f.txt\n@@\n a\n-b\n+c\n*** End Patch";
        let provider = ScriptedProvider::new()
            .call("apply_patch", json!({ "input": patch }))
            .text("done");
        let store = std::sync::Arc::new(MemoryStore::new());
        let rt = Runtime::builder()
            .provider(provider)
            .store(store.clone())
            .env(manifatura::tools::Local::new(&dir).unwrap())
            .build();
        let session = rt.session(&Agent::new("x").tool(apply_patch()), SessionId::from("s"));
        let mut events = session.subscribe();
        session.prompt("go").await.unwrap().wait().await.unwrap();
        let mut order = Vec::new();
        while let Ok(event) = events.try_recv() {
            match event {
                Event::Custom { kind, data, .. } if kind == KIND => {
                    order.push(data["files"][0]["hunks"][0]["lines"].clone())
                }
                Event::ActionResult { .. } => order.push(json!("result")),
                _ => {}
            }
        }
        assert_eq!(order, [json!([" a", "-b", "+c"]), json!("result")]);
        let entries = store.load(&SessionId::from("s")).await.unwrap();
        assert!(
            entries
                .iter()
                .any(|e| matches!(&e.record, Record::Custom { kind, .. } if kind == KIND))
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
