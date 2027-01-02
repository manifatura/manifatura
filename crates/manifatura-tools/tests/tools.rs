use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use manifatura_core::{DirEntry, Env, ExecSpec, Process, Stat, Tool, ToolCx, ToolResult};
use manifatura_tools::Local;
use manifatura_tools::*;
use serde_json::{Value, json};

struct Ws {
    dir: PathBuf,
    env: Arc<dyn Env>,
}

impl Ws {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("mf-tools-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let env: Arc<dyn Env> = Arc::new(Local::new(&dir).unwrap());
        Self {
            dir: std::fs::canonicalize(&dir).unwrap(),
            env,
        }
    }

    fn file(&self, rel: &str, text: &str) {
        let p = self.dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn text(&self, rel: &str) -> String {
        std::fs::read_to_string(self.dir.join(rel)).unwrap()
    }

    async fn call(&self, tool: &Tool, input: Value) -> ToolResult {
        tool.call(input, ToolCx::detached("c").with_env(self.env.clone()))
            .await
            .unwrap()
    }
}

impl Drop for Ws {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(feature = "images")]
#[tokio::test]
async fn read_shows_an_image_by_its_bytes_and_says_which_file_it_is() {
    // One pixel, which can be seen through.
    const PNG: &[u8] =
        b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0\x1f\x15\xc4\x89\
        \0\0\0\rIDATx\xdac\xfc\xcf\xc0P\x0f\0\x04\x85\x01\x80\x84\xa9\x8c!\0\0\0\0IEND\xaeB`\x82";
    let ws = Ws::new("image");
    std::fs::write(ws.dir.join("shot.dat"), PNG).unwrap();
    std::fs::write(ws.dir.join("cut.png"), &PNG[..40]).unwrap();
    std::fs::write(ws.dir.join("a.bin"), b"a\0b").unwrap();
    let r = ws.call(&read(), json!({"path": "shot.dat"})).await;
    assert_eq!(
        r.output,
        "shot.dat: PNG image, 1x1 pixels, transparent parts shown white."
    );
    assert_eq!(r.media[0].media_type, "image/png");
    let r = ws.call(&read(), json!({"path": "cut.png"})).await;
    assert!(r.is_error && r.media.is_empty(), "{r:?}");
    assert!(
        r.output
            .starts_with("cut.png is a PNG image that can't be opened")
    );
    let r = ws.call(&read(), json!({"path": "a.bin"})).await;
    assert_eq!(r.output, "a.bin is a binary file (3 bytes); not shown.");
}

#[tokio::test]
async fn read_numbers_lines_and_pages() {
    let ws = Ws::new("read");
    let read = read();
    let body: String = (1..=5).map(|i| format!("l{i}\n")).collect();
    ws.file("a.txt", &body);
    let r = ws
        .call(&read, json!({"path": "a.txt", "offset": 2, "limit": 2}))
        .await;
    assert!(!r.is_error);
    assert!(
        r.output.starts_with("     2\tl2\n     3\tl3\n"),
        "{}",
        r.output
    );
    assert!(r.output.contains("Use offset=4 to continue"));
    // A workspace path without its leading slash still resolves.
    let stripped = ws
        .dir
        .join("a.txt")
        .to_str()
        .unwrap()
        .trim_start_matches('/')
        .to_string();
    assert!(!ws.call(&read, json!({"path": stripped})).await.is_error);
    let r = ws.call(&read, json!({"path": "missing.txt"})).await;
    assert!(r.is_error && r.output.contains("not found"));
    let r = ws.call(&read, json!({"path": "."})).await;
    assert!(r.is_error && r.output.contains("directory"));
}

#[tokio::test]
async fn grep_and_glob_respect_gitignore() {
    let ws = Ws::new("search");
    ws.file(".gitignore", "target/\n");
    ws.file("src/main.rs", "fn main() {\n    println!(\"hello\");\n}\n");
    ws.file("src/lib.rs", "pub fn hello() {}\n");
    ws.file("target/out.rs", "hello from build output\n");
    let r = ws.call(&grep(), json!({"pattern": "hello"})).await;
    assert!(r.output.contains("src/main.rs:2:"), "{}", r.output);
    assert!(r.output.contains("src/lib.rs:1:"));
    assert!(!r.output.contains("target/"));
    let r = ws
        .call(
            &grep(),
            json!({"pattern": "HELLO", "ignore_case": true, "glob": "*.rs", "path": "src/lib.rs"}),
        )
        .await;
    assert_eq!(r.output.trim(), "src/lib.rs:1: pub fn hello() {}");
    let r = ws.call(&grep(), json!({"pattern": "("})).await;
    assert!(r.is_error);

    let r = ws.call(&glob(), json!({"pattern": "**/*.rs"})).await;
    let mut found: Vec<&str> = r.output.lines().collect();
    found.sort();
    assert_eq!(found, ["src/lib.rs", "src/main.rs"]);
}

#[tokio::test]
async fn grep_shows_the_match_in_a_long_line() {
    let ws = Ws::new("long-lines");
    let pad = "é".repeat(1000);
    ws.file("start.json", &format!("KEY-1 {pad}\n"));
    ws.file("middle.json", &format!("{pad} KEY-2 {pad}\n"));
    ws.file("end.json", &format!("{pad} KEY-3\n"));
    ws.file("twice.json", &format!("KEY-4 {pad} KEY-5 {pad} KEY-6\n"));
    ws.file("fits.json", &format!("{} KEY-7\n", "é".repeat(294)));
    let line = async |file: &str, pattern: &str| {
        let input = json!({"pattern": pattern, "path": file});
        let r = ws.call(&grep(), input).await;
        let shown = r.output.strip_prefix(&format!("{file}:1: ")).unwrap();
        shown.trim_end().to_string()
    };
    let key = "KEY-[0-9]";

    // The start of the line stays when the match is in it.
    let start = line("start.json", key).await;
    assert!(start.starts_with("KEY-1 é"), "{start}");
    assert!(start.ends_with("é… [line truncated]"), "{start}");
    // Otherwise the match comes with what is around it, and both cuts are marked.
    let middle = line("middle.json", key).await;
    assert!(middle.starts_with("…é"), "{middle}");
    assert!(middle.contains("é KEY-2 é"), "{middle}");
    assert!(middle.ends_with("é… [line truncated]"), "{middle}");
    assert!(middle.chars().count() < 330, "{middle}");
    let end = line("end.json", key).await;
    assert!(end.starts_with("…é"), "{end}");
    assert!(end.ends_with("é KEY-3 [line truncated]"), "{end}");
    // Matches left out are counted.
    let twice = line("twice.json", key).await;
    assert!(
        twice.ends_with("… [line truncated; 2 more matches in it]"),
        "{twice}"
    );
    // A match longer than what is shown is shown from its start.
    let long = line("middle.json", "KEY-2 .*").await;
    assert!(long.starts_with("…KEY-2 é"), "{long}");
    // A line that fits is whole.
    let fits = line("fits.json", key).await;
    assert!(fits.starts_with('é') && fits.ends_with("é KEY-7"), "{fits}");
}

#[tokio::test]
async fn script_tool_gets_json_on_stdin() {
    let ws = Ws::new("script");
    let t = ScriptTool::new(
        "shout",
        "Upper-case text.",
        json!({"type": "object", "properties": {"text": {"type": "string"}}}),
        vec!["sh".into(), "-c".into(), "tr a-z A-Z".into()],
    )
    .build();
    let r = ws.call(&t, json!({"text": "hi"})).await;
    assert_eq!(r.output, "{\"TEXT\":\"HI\"}");
    let fail = ScriptTool::new(
        "f",
        "fails",
        json!({"type": "object"}),
        vec!["sh".into(), "-c".into(), "echo bad >&2; exit 4".into()],
    )
    .build();
    let r = ws.call(&fail, json!({})).await;
    assert!(
        r.is_error && r.output.starts_with("exit code 4\nbad"),
        "{}",
        r.output
    );
}

#[test]
fn file_tools_offer_one_writer_and_no_shell() {
    let defaults = file_tools();
    assert_eq!(
        defaults.iter().map(Tool::name).collect::<Vec<_>>(),
        ["read", "grep", "glob", "apply_patch"]
    );
    assert_eq!(by_name(&["read", "apply_patch"]).unwrap().len(), 2);
    assert_eq!(by_name(NAMES).unwrap().len(), NAMES.len());
    for name in ["bash", "exec_command", "write_stdin"] {
        assert!(by_name(&[name]).is_err());
    }
}

/// `Local`, but reporting itself as remote, so tools take their `Env`-only paths.
struct Remote(Local);

#[async_trait::async_trait]
impl Env for Remote {
    fn cwd(&self) -> &Path {
        self.0.cwd()
    }
    fn temp_dir(&self) -> &Path {
        self.0.temp_dir()
    }
    fn describe(&self) -> String {
        "remote (test)".into()
    }
    fn is_local(&self) -> bool {
        false
    }
    async fn exec(&self, spec: ExecSpec) -> std::io::Result<Box<dyn Process>> {
        self.0.exec(spec).await
    }
    async fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        self.0.read(path).await
    }
    async fn write(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        self.0.write(path, bytes).await
    }
    async fn stat(&self, path: &Path) -> std::io::Result<Option<Stat>> {
        self.0.stat(path).await
    }
    async fn list(&self, path: &Path) -> std::io::Result<Vec<DirEntry>> {
        self.0.list(path).await
    }
    async fn remove(&self, path: &Path, recursive: bool) -> std::io::Result<()> {
        self.0.remove(path, recursive).await
    }
}

fn remote(name: &str) -> Ws {
    let mut ws = Ws::new(name);
    ws.env = Arc::new(Remote(Local::new(&ws.dir).unwrap()));
    ws
}

#[tokio::test]
async fn remote_glob_counts_every_match() {
    let ws = remote("remote-glob-many");
    for i in 0..503 {
        ws.file(&format!("f{i:03}.txt"), "");
    }
    let r = ws.call(&glob(), json!({"pattern": "*.txt"})).await;
    let lines: Vec<&str> = r.output.lines().collect();
    assert_eq!(lines.len(), 501, "{}", r.output);
    assert_eq!(lines[0], "f000.txt");
    assert_eq!(
        lines[500],
        "[3 more not shown; in path order; use a narrower pattern]"
    );

    // A short list is newest first, as with a local env.
    let ws = remote("remote-glob-few");
    ws.file("old.txt", "");
    std::thread::sleep(Duration::from_millis(20));
    ws.file("new.txt", "");
    let r = ws.call(&glob(), json!({"pattern": "*.txt"})).await;
    assert_eq!(r.output, "new.txt\nold.txt");
}

#[tokio::test]
async fn apply_patch_adds_updates_moves_and_deletes_or_changes_nothing() {
    let ws = Ws::new("patch");
    let patch = apply_patch();
    assert!(patch.spec().format.is_text());
    ws.file("src/a.rs", "fn a() {\n    old();\n}\n");
    ws.file("gone.txt", "bye\n");
    ws.file("keep.txt", "keep\n");

    let r = ws
        .call(
            &patch,
            json!({ "input": "*** Begin Patch\n\
                *** Add File: notes/new.md\n+# New\n\
                *** Update File: src/a.rs\n*** Move to: src/b.rs\n@@ fn a() {\n-    old();\n+    new();\n\
                *** Delete File: gone.txt\n\
                *** End Patch" }),
        )
        .await;
    assert!(!r.is_error, "{}", r.output);
    assert_eq!(
        r.output,
        "Success. Updated the following files:\nA notes/new.md\nM src/b.rs\nD gone.txt"
    );
    assert_eq!(ws.text("notes/new.md"), "# New\n");
    assert_eq!(ws.text("src/b.rs"), "fn a() {\n    new();\n}\n");
    assert!(!ws.dir.join("src/a.rs").exists() && !ws.dir.join("gone.txt").exists());

    // The second update fails, so the first is not written either.
    let r = ws
        .call(
            &patch,
            json!({ "input": "*** Begin Patch\n\
                *** Update File: keep.txt\n@@\n-keep\n+changed\n\
                *** Update File: src/b.rs\n@@\n-missing();\n+x();\n\
                *** End Patch" }),
        )
        .await;
    assert!(
        r.is_error
            && r.output
                .contains("failed to find the expected lines in src/b.rs")
    );
    assert_eq!(ws.text("keep.txt"), "keep\n");

    let r = ws
        .call(
            &patch,
            json!({ "input": "*** Begin Patch\n*** Update File: nope.rs\n@@\n-a\n+b\n*** End Patch" }),
        )
        .await;
    assert!(r.is_error && r.output.contains("file not found: nope.rs"));
}

#[tokio::test]
async fn edit_replaces_exact_text_or_changes_nothing() {
    let ws = Ws::new("edit");
    let edit = edit();
    let before = "fn a() {\n    old();\n}\n\nfn b() {\n    old();\n}\n";
    ws.file("src/a.rs", before);
    let call = |edits: Value| ws.call(&edit, json!({"path": "src/a.rs", "edits": edits}));

    // What cannot be placed is refused, and names the edit at fault.
    for (edits, says) in [
        (json!([]), "`edits` is empty"),
        (
            json!([{"old_text": "", "new_text": "x"}]),
            "old_text is empty",
        ),
        (json!([{"old_text": "}", "new_text": "}"}]), "are the same"),
        (
            json!([{"old_text": "    old();", "new_text": "x"}]),
            "occurs more than once in src/a.rs",
        ),
        (
            json!([{"old_text": "fn a", "new_text": "fn c"}, {"old_text": "nope", "new_text": "x"}]),
            "old_text of edit 2 was not found in src/a.rs",
        ),
        (
            json!([{"old_text": "fn a() {", "new_text": "x"}, {"old_text": "a() {\n", "new_text": "y"}]),
            "overlap",
        ),
    ] {
        let r = call(edits).await;
        assert!(
            r.is_error && r.output.contains(says),
            "{says}: {}",
            r.output
        );
        assert_eq!(ws.text("src/a.rs"), before);
    }

    // Each is matched against the file as it was, in any order.
    let r = call(json!([
        {"old_text": "fn b() {\n    old();", "new_text": "fn b() {\n    a();"},
        {"old_text": "fn a() {\n    old();\n", "new_text": "fn a() {\n"}
    ]))
    .await;
    assert!(!r.is_error, "{}", r.output);
    assert_eq!(r.output, "Edited src/a.rs in 2 places.");
    assert_eq!(
        ws.text("src/a.rs"),
        "fn a() {\n}\n\nfn b() {\n    a();\n}\n"
    );

    // Text that overlaps itself is in two places.
    ws.file("aaa.txt", "éaéaé");
    let input = json!({"path": "aaa.txt", "edits": [{"old_text": "éaé", "new_text": "x"}]});
    assert!(
        ws.call(&edit, input)
            .await
            .output
            .contains("more than once")
    );

    let input = json!({"path": "nope.rs", "edits": [{"old_text": "a", "new_text": "b"}]});
    let r = ws.call(&edit, input).await;
    assert!(
        r.is_error
            && r.output.contains("file not found: nope.rs")
            && r.output.contains("use write")
    );
}

#[tokio::test]
async fn edit_keeps_the_files_line_endings() {
    let ws = Ws::new("edit-crlf");
    ws.file("a.txt", "one\r\ntwo\r\nthree");
    let input = json!({"path": "a.txt", "edits": [{"old_text": "one\ntwo", "new_text": "1\n2"}]});
    let r = ws.call(&edit(), input).await;
    assert!(!r.is_error, "{}", r.output);
    assert_eq!(ws.text("a.txt"), "1\r\n2\r\nthree");
}

#[tokio::test]
async fn write_creates_or_replaces_a_whole_file() {
    let ws = Ws::new("write");
    let write = write();
    let r = ws
        .call(
            &write,
            json!({"path": "new/dir/a.txt", "content": "+ as is\n"}),
        )
        .await;
    assert_eq!(r.output, "Created new/dir/a.txt (8 bytes).");
    assert_eq!(ws.text("new/dir/a.txt"), "+ as is\n");
    let r = ws
        .call(&write, json!({"path": "new/dir/a.txt", "content": ""}))
        .await;
    assert_eq!(r.output, "Replaced new/dir/a.txt (0 bytes).");
    assert_eq!(ws.text("new/dir/a.txt"), "");
    let r = ws
        .call(&write, json!({"path": "new/dir", "content": "x"}))
        .await;
    assert!(
        r.is_error && r.output.contains("is a directory"),
        "{}",
        r.output
    );
}

#[tokio::test]
async fn calls_that_change_one_file_take_turns() {
    let ws = Ws::new("edit-race");
    let lines: String = (0..20).map(|n| format!("line {n};\n")).collect();
    ws.file("a.txt", &lines);
    // A tool per call, as sessions of their own would have.
    let calls = (0..20).map(|n| {
        let env = ws.env.clone();
        tokio::spawn(async move {
            let (old, new) = (format!("line {n};"), format!("done {n};"));
            let cx = ToolCx::detached("c").with_env(env);
            let (tool, input) = match n % 2 {
                0 => (
                    edit(),
                    json!({"path": "a.txt", "edits": [{"old_text": old, "new_text": new}]}),
                ),
                _ => (
                    apply_patch(),
                    json!({"input": format!("*** Begin Patch\n*** Update File: a.txt\n@@\n-{old}\n+{new}\n*** End Patch")}),
                ),
            };
            let r = tool.call(input, cx).await.unwrap();
            assert!(!r.is_error, "{}", r.output);
        })
    });
    for call in calls.collect::<Vec<_>>() {
        call.await.unwrap();
    }
    assert_eq!(ws.text("a.txt"), lines.replace("line", "done"));
}

#[test]
fn the_patch_description_holds_however_the_patch_is_sent() {
    // Only some providers let a model write the text raw; for the rest it is a JSON field.
    assert!(!apply_patch().spec().description.contains("JSON"));
}

#[tokio::test]
async fn a_spawned_program_talks_over_its_pipes() {
    use manifatura_core::{Env, SpawnSpec};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let dir = std::env::temp_dir().join(format!("mf-spawn-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let env = manifatura_tools::Local::new(&dir).unwrap();
    let mut spawned = env
        .spawn(
            SpawnSpec::new(["/bin/sh", "-c", "read line; echo \"got $line $GREETING\""])
                .env("GREETING", "hi"),
        )
        .await
        .unwrap();
    spawned.stdin.write_all(b"ping\n").await.unwrap();
    let mut out = BufReader::new(spawned.stdout).lines();
    let line = out.next_line().await.unwrap().unwrap();
    assert_eq!(line, "got ping hi");
    assert_eq!(spawned.process.wait().await.unwrap(), 0);
    let _ = std::fs::remove_dir_all(dir);
}
