//! Programs as hooks: each event's mapping, what counts as an answer and as a failure, and
//! that answers don't depend on the order commands finish in.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use manifatura_actions::{Actions, MemoryJournal};
use manifatura_core::*;
use manifatura_kit::command::{
    CommandHook, CommandHooks, HookEnv, HookPoint, InvalidHook, Limits, OnFailure, RECORD_KIND,
};
use manifatura_kit::task::{Subagent, TASK_TOOL, Task};
use manifatura_testing::{MemoryEnv, ScriptedProvider};
use manifatura_tools::Local;
use serde_json::{Value, json};

/// A directory of its own, removed at the end.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("mf-command-{name}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir.canonicalize().unwrap())
    }

    /// An executable shell script called `name` with `body`.
    fn script(&self, name: &str, body: &str) -> String {
        let path = self.0.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn limits() -> Limits {
    Limits::new(Duration::from_secs(10), 64 * 1024)
}

fn hook(event: HookPoint, script: String, on_failure: OnFailure) -> CommandHook {
    CommandHook::new(event, [script], limits(), on_failure)
}

fn counting(name: &str, runs: Arc<AtomicUsize>) -> Tool {
    Tool::new(name, "test tool").run_json(json!({"type": "object"}), move |_: Value, _| {
        runs.fetch_add(1, Ordering::SeqCst);
        async move { Ok("ran") }
    })
}

/// A runtime on `p` whose agent runs in `dir`, with `tools` and the commands' hooks.
fn session(
    p: &ScriptedProvider,
    dir: &Path,
    tools: Vec<Tool>,
    hooks: &CommandHooks,
) -> (Session, Arc<dyn Store>) {
    let mut agent = Agent::new("x")
        .env(Local::new(dir).unwrap())
        .hooks(hooks.hooks())
        .hooks(manifatura_kit::tool_failures());
    for t in tools {
        agent = agent.tool(t);
    }
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let rt = Runtime::builder()
        .provider(p.clone())
        .store(store.clone())
        .runner(Actions::new().journal(MemoryJournal::new()))
        .build();
    (rt.session(&agent, SessionId::new()), store)
}

fn commands(hooks: impl IntoIterator<Item = CommandHook>) -> CommandHooks {
    CommandHooks::new(hooks, HookEnv::Session, |a| {
        (a.name == "t").then(|| "shell".to_string())
    })
    .unwrap()
}

/// Everything the model read in request `n`, as one string.
fn read(p: &ScriptedProvider, n: usize) -> String {
    let r = &p.requests()[n];
    let mut out = r.system.clone();
    for m in &r.messages {
        for c in &m.content {
            match c {
                Content::Text { text, .. } => out.push_str(text),
                Content::ToolResult { output, .. } => out.push_str(output),
                _ => {}
            }
        }
    }
    out
}

/// The `said` of each command run the session recorded.
async fn said((s, store): &(Session, Arc<dyn Store>)) -> Vec<Value> {
    store
        .load(s.id())
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.record {
            Record::Custom { kind, data } if kind == RECORD_KIND => Some(data["said"].clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_pre_tool_use_deny_refuses_the_call_and_an_allow_only_means_no_objection() {
    let dir = Dir::new("deny");
    let deny = dir.script("deny", r#"echo '{"decision":"deny","reason":"no pushes"}'"#);
    let allow = dir.script("allow", r#"echo '{"decision":"allow"}'"#);
    let hooks = commands([
        hook(HookPoint::PreToolUse, deny, OnFailure::Ignore).matching(|a| a.name == "t"),
        hook(HookPoint::PreToolUse, allow, OnFailure::Ignore),
    ]);
    let (runs, others) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let p = ScriptedProvider::new()
        .calls(&[("t", json!({})), ("other", json!({}))])
        .text("ok");
    let run = session(
        &p,
        &dir.0,
        vec![
            counting("t", runs.clone()),
            counting("other", others.clone()),
        ],
        &hooks,
    );
    run.0.prompt("go").await.unwrap().wait().await.unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 0, "denied");
    assert_eq!(others.load(Ordering::SeqCst), 1, "not matched, and allowed");
    assert!(read(&p, 1).contains("no pushes"));
}

#[tokio::test]
async fn a_command_gets_the_event_as_json_on_its_standard_input() {
    let dir = Dir::new("payload");
    let seen = dir.0.join("seen.json");
    let dump = dir.script("dump", &format!("/bin/cat > '{}'", seen.display()));
    let hooks = commands([hook(HookPoint::PreToolUse, dump, OnFailure::Ignore)]);
    let p = ScriptedProvider::new()
        .call("t", json!({"cmd": "ls"}))
        .text("ok");
    let run = session(&p, &dir.0, vec![counting("t", Arc::default())], &hooks);
    run.0.prompt("go").await.unwrap().wait().await.unwrap();
    let v: Value = serde_json::from_slice(&std::fs::read(&seen).unwrap()).unwrap();
    assert_eq!(v["hook_event_name"], "PreToolUse");
    assert_eq!(v["session_id"], run.0.id().to_string());
    assert_eq!(v["cwd"], dir.0.display().to_string());
    assert_eq!(v["tool_name"], "t");
    assert_eq!(v["tool_input"], json!({"cmd": "ls"}));
    assert_eq!(v["tool_profile"], "shell");
    assert!(v["tool_use_id"].is_string());
}

#[tokio::test]
async fn context_reaches_the_model_from_session_start_and_post_tool_use() {
    let dir = Dir::new("context");
    let start = dir.script("start", r#"echo '{"additional_context":"on branch main"}'"#);
    let after = dir.script(
        "after",
        r#"echo '{"additional_context":"lint: 2 warnings"}'"#,
    );
    let hooks = commands([
        hook(HookPoint::SessionStart, start, OnFailure::Ignore),
        hook(HookPoint::PostToolUse, after, OnFailure::Ignore),
    ]);
    let p = ScriptedProvider::new().call("t", json!({})).text("ok");
    let run = session(&p, &dir.0, vec![counting("t", Arc::default())], &hooks);
    run.0.prompt("go").await.unwrap().wait().await.unwrap();
    assert!(read(&p, 0).contains("on branch main"), "{}", read(&p, 0));
    assert!(!read(&p, 0).contains("lint: 2 warnings"));
    assert!(read(&p, 1).contains("lint: 2 warnings"));
}

#[tokio::test]
async fn a_user_prompt_submit_deny_drops_the_prompt() {
    let dir = Dir::new("prompt");
    let deny = dir.script(
        "deny",
        r#"/bin/cat | /usr/bin/grep -q secret && echo '{"decision":"deny","reason":"has a secret"}'; exit 0"#,
    );
    let hooks = commands([hook(HookPoint::UserPromptSubmit, deny, OnFailure::Ignore)]);
    let p = ScriptedProvider::new().text("ok").text("ok");
    let run = session(&p, &dir.0, vec![], &hooks);
    run.0
        .prompt("the secret is 42")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert!(
        p.requests().is_empty(),
        "no model call for a dropped prompt"
    );
    run.0.prompt("hello").await.unwrap().wait().await.unwrap();
    assert_eq!(p.requests().len(), 1);
    assert_eq!(
        said(&run).await[0],
        json!({"decision": "deny", "reason": "has a secret"})
    );
}

#[tokio::test]
async fn a_stop_continue_keeps_the_turn_going_once() {
    let dir = Dir::new("stop");
    // Continues unless already in a continuation.
    let stop = dir.script(
        "stop",
        r#"/bin/cat | /usr/bin/grep -q '"continuation_active":false' && echo '{"decision":"continue","reason":"run the tests"}'; exit 0"#,
    );
    let hooks = commands([hook(HookPoint::Stop, stop, OnFailure::Ignore)]);
    let p = ScriptedProvider::new().text("done").text("tested");
    let run = session(&p, &dir.0, vec![], &hooks);
    run.0.prompt("go").await.unwrap().wait().await.unwrap();
    assert_eq!(p.requests().len(), 2);
    assert!(read(&p, 1).contains("run the tests"));
}

#[tokio::test]
async fn a_failure_is_never_a_decision_and_does_what_on_failure_says() {
    let dir = Dir::new("failures");
    let cases = [
        ("exit", "exit 1"),
        ("slow", "/bin/sleep 5"),
        ("loud", "/usr/bin/yes | /usr/bin/head -c 100000"),
        ("notjson", "echo 'not json'"),
        ("array", "echo '[]'"),
        ("wrong", r#"echo '{"decision":"continue","reason":"x"}'"#),
        ("unknown", r#"echo '{"decision":"maybe"}'"#),
    ];
    for (name, body) in cases {
        for (on_failure, runs_after) in [(OnFailure::Ignore, 1), (OnFailure::Block, 0)] {
            let script = dir.script(name, body);
            let h = CommandHook::new(
                HookPoint::PreToolUse,
                [script],
                Limits::new(Duration::from_millis(500), 1024),
                on_failure,
            );
            let runs = Arc::new(AtomicUsize::new(0));
            let p = ScriptedProvider::new().call("t", json!({})).text("ok");
            let run = session(
                &p,
                &dir.0,
                vec![counting("t", runs.clone())],
                &commands([h]),
            );
            run.0.prompt("go").await.unwrap().wait().await.unwrap();
            assert_eq!(
                runs.load(Ordering::SeqCst),
                runs_after,
                "{name} {on_failure:?}"
            );
            assert!(said(&run).await[0]["failure"].is_string(), "{name}");
        }
    }
}

#[tokio::test]
async fn empty_output_is_no_opinion() {
    let dir = Dir::new("empty");
    let quiet = dir.script("quiet", "exit 0");
    let runs = Arc::new(AtomicUsize::new(0));
    let p = ScriptedProvider::new().call("t", json!({})).text("ok");
    let hooks = commands([hook(HookPoint::PreToolUse, quiet, OnFailure::Block)]);
    let run = session(&p, &dir.0, vec![counting("t", runs.clone())], &hooks);
    run.0.prompt("go").await.unwrap().wait().await.unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert_eq!(
        said(&run).await[0],
        json!({"decision": null, "reason": null})
    );
}

#[tokio::test]
async fn answers_dont_depend_on_the_order_commands_finish_in() {
    let dir = Dir::new("order");
    let slow = dir.script(
        "slow",
        r#"/bin/sleep 0.3; echo '{"decision":"deny","reason":"first"}'"#,
    );
    let fast = dir.script("fast", r#"echo '{"decision":"deny","reason":"second"}'"#);
    let hooks = commands([
        hook(HookPoint::PreToolUse, slow, OnFailure::Ignore),
        hook(HookPoint::PreToolUse, fast, OnFailure::Ignore),
    ]);
    let p = ScriptedProvider::new().call("t", json!({})).text("ok");
    let run = session(&p, &dir.0, vec![counting("t", Arc::default())], &hooks);
    run.0.prompt("go").await.unwrap().wait().await.unwrap();
    assert!(read(&p, 1).contains("first; second"), "{}", read(&p, 1));
}

#[tokio::test]
async fn commands_run_in_the_env_they_are_given() {
    // An env that can't start programs: a command given it fails, and `Block` refuses.
    let dir = Dir::new("given");
    let allow = dir.script("allow", "exit 0");
    let hooks = CommandHooks::new(
        [hook(HookPoint::PreToolUse, allow, OnFailure::Block)],
        HookEnv::Given(Arc::new(MemoryEnv::new("/work"))),
        |_| None,
    )
    .unwrap();
    let runs = Arc::new(AtomicUsize::new(0));
    let p = ScriptedProvider::new().call("t", json!({})).text("ok");
    let run = session(&p, &dir.0, vec![counting("t", runs.clone())], &hooks);
    run.0.prompt("go").await.unwrap().wait().await.unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 0);
}

#[test]
fn hooks_that_cant_mean_anything_are_refused() {
    let block_after = CommandHook::new(HookPoint::PostToolUse, ["x"], limits(), OnFailure::Block);
    let matched_stop =
        CommandHook::new(HookPoint::Stop, ["x"], limits(), OnFailure::Ignore).matching(|_| true);
    let empty = CommandHook::new(
        HookPoint::Stop,
        Vec::<String>::new(),
        limits(),
        OnFailure::Ignore,
    );
    let build = |h: CommandHook| CommandHooks::new([h], HookEnv::Session, |_| None).unwrap_err();
    assert!(matches!(
        build(block_after),
        InvalidHook::BlockWithNothingToRefuse { .. }
    ));
    assert!(matches!(
        build(matched_stop),
        InvalidHook::MatcherOnNonToolEvent { .. }
    ));
    assert!(matches!(build(empty), InvalidHook::EmptyArgv { .. }));
}

#[test]
fn the_digest_changes_with_the_script_it_runs() {
    let dir = Dir::new("digest");
    let script = dir.script("check", "exit 0");
    let h = hook(HookPoint::Stop, script.clone(), OnFailure::Ignore);
    let before = h.digest();
    assert_eq!(before, h.digest());
    dir.script("check", "exit 1");
    assert_ne!(before, h.digest());
    let longer = CommandHook::new(
        HookPoint::Stop,
        [script],
        Limits::new(Duration::from_secs(11), 64 * 1024),
        OnFailure::Ignore,
    );
    assert_ne!(h.digest(), longer.digest());
}

/// Compacts everything but the last message into "the summary".
struct Fixed;

#[async_trait::async_trait]
impl Compactor for Fixed {
    fn keep_recent_tokens(&self, _: u64) -> u64 {
        0
    }
    async fn summarize(&self, _: &CompactPlan, _: &CompactCx) -> Result<String, CompactionError> {
        Ok("the summary".into())
    }
}

/// A `SessionStart` hook that adds `context` and logs what it was given to `name`.log.
fn starting(dir: &Dir, name: &str, context: &str) -> CommandHook {
    let log = dir.0.join(format!("{name}.log")).display().to_string();
    let script = dir.script(
        name,
        &format!(
            "/bin/cat >> '{log}'; echo >> '{log}'\necho '{{\"additional_context\":\"{context}\"}}'"
        ),
    );
    hook(HookPoint::SessionStart, script, OnFailure::Ignore)
}

/// What each run of the hook `name` was given.
fn runs(dir: &Dir, name: &str) -> Vec<Value> {
    std::fs::read_to_string(dir.0.join(format!("{name}.log")))
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn runtime(p: &ScriptedProvider, store: &Arc<dyn Store>) -> Runtime {
    Runtime::builder()
        .provider(p.clone())
        .store(store.clone())
        .runner(Actions::new().journal(MemoryJournal::new()))
        .build()
}

async fn say(s: &Session, text: &str) {
    s.prompt(text).await.unwrap().wait().await.unwrap();
}

/// Where `text` is in what the model read in request `n`, which has it once.
fn once(p: &ScriptedProvider, n: usize, text: &str) -> usize {
    let read = read(p, n);
    assert_eq!(read.matches(text).count(), 1, "{text:?} in {read}");
    read.find(text).unwrap()
}

#[tokio::test]
async fn session_start_context_outlives_each_compaction_without_running_again() {
    let dir = Dir::new("compact");
    let hooks = commands([starting(&dir, "start", "the rules")]);
    let p = ScriptedProvider::new()
        .text("one")
        .text("two")
        .text("three")
        .text("four");
    let (s, _store) = session(&p, &dir.0, vec![], &hooks);
    say(&s, "a").await;
    say(&s, "b").await;
    for (n, text) in [(2, "c"), (3, "d")] {
        assert!(s.compact(Arc::new(Fixed), None).await.unwrap().summarized);
        say(&s, text).await;
        assert!(once(&p, n, "the summary") < once(&p, n, "the rules"));
    }
    let given = runs(&dir, "start");
    assert_eq!(
        given,
        [json!({
            "hook_event_name": "SessionStart",
            "session_id": s.id().to_string(),
            "cwd": dir.0.display().to_string(),
        })]
    );
}

#[tokio::test]
async fn session_start_context_is_in_the_request_after_a_compaction_within_a_turn() {
    let dir = Dir::new("overflow");
    let hooks = commands([starting(&dir, "start", "the rules")]);
    let p = ScriptedProvider::new()
        .text("one")
        .text("two")
        .respond(Response::error(ErrorKind::ContextOverflow, "too long"))
        .text("three");
    let agent = Agent::new("x")
        .env(Local::new(&dir.0).unwrap())
        .hooks(hooks.hooks())
        .hooks(manifatura_kit::compaction::on_overflow(Arc::new(Fixed)));
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let s = runtime(&p, &store).session(&agent, SessionId::new());
    for text in ["a", "b", "c"] {
        say(&s, text).await;
    }
    assert!(once(&p, 3, "the summary") < once(&p, 3, "the rules"));
    assert_eq!(runs(&dir, "start").len(), 1);
}

#[tokio::test]
async fn session_start_runs_once_per_new_session_a_fork_included_and_not_on_a_resume() {
    let dir = Dir::new("resume");
    let hooks = commands([starting(&dir, "start", "the rules")]);
    let agent = Agent::new("x")
        .env(Local::new(&dir.0).unwrap())
        .hooks(hooks.hooks());
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let id = SessionId::new();
    let p = ScriptedProvider::new().text("one").text("two");
    {
        let rt = runtime(&p, &store);
        let s = rt.session(&agent, id.clone());
        say(&s, "a").await;
        say(&s, "b").await;
    }

    let p = ScriptedProvider::new()
        .text("three")
        .text("four")
        .text("five");
    let rt = runtime(&p, &store);
    let s = rt.session(&agent, id.clone());
    say(&s, "c").await;
    once(&p, 0, "the rules");
    s.compact(Arc::new(Fixed), None).await.unwrap();
    say(&s, "d").await;
    once(&p, 1, "the rules");
    assert_eq!(runs(&dir, "start").len(), 1);

    let message = store
        .load(&id)
        .await
        .unwrap()
        .into_iter()
        .find(|e| matches!(&e.record, Record::Message { message } if message.text() == "b"))
        .unwrap()
        .id;
    let fork = s.fork(message, SessionId::new()).await.unwrap();
    say(&fork, "another way").await;
    let ids: Vec<Value> = runs(&dir, "start")
        .into_iter()
        .map(|v| v["session_id"].clone())
        .collect();
    assert_eq!(ids, [json!(id.to_string()), json!(fork.id().to_string())]);
}

#[tokio::test]
async fn session_start_does_not_run_in_a_subagent() {
    let dir = Dir::new("subagent");
    let hooks = commands([starting(&dir, "start", "the rules")]);
    let p = ScriptedProvider::new()
        .call(
            TASK_TOOL,
            json!({"agent": "explore", "description": "look", "prompt": "Look."}),
        )
        .text("found it")
        .text("ok");
    let explore = Subagent::new("explore", "Reads code.");
    let (s, _store) = session(&p, &dir.0, vec![Task::new([explore]).tool()], &hooks);
    say(&s, "go").await;
    assert_eq!(p.requests().len(), 3);
    once(&p, 0, "the rules");
    assert!(!read(&p, 1).contains("the rules"), "{}", read(&p, 1));
    let given = runs(&dir, "start");
    assert_eq!(given.len(), 1);
    assert_eq!(given[0]["session_id"], s.id().to_string());
}

#[tokio::test]
async fn each_bundle_keeps_its_own_session_start_context() {
    let dir = Dir::new("bundles");
    let one = commands([starting(&dir, "one", "first rules")]);
    let two = commands([starting(&dir, "two", "second rules")]);
    let agent = Agent::new("x")
        .env(Local::new(&dir.0).unwrap())
        .hooks(one.hooks())
        .hooks(two.hooks());
    let p = ScriptedProvider::new().text("1").text("2").text("3");
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let s = runtime(&p, &store).session(&agent, SessionId::new());
    say(&s, "a").await;
    say(&s, "b").await;
    s.compact(Arc::new(Fixed), None).await.unwrap();
    say(&s, "c").await;
    once(&p, 2, "first rules");
    once(&p, 2, "second rules");
}

#[tokio::test]
async fn a_session_start_that_failed_is_not_run_again() {
    let dir = Dir::new("failed-start");
    let log = dir.0.join("ran").display().to_string();
    let start = dir.script("start", &format!("echo ran >> '{log}'\nexit 1"));
    let hooks = commands([hook(HookPoint::SessionStart, start, OnFailure::Ignore)]);
    let agent = Agent::new("x")
        .env(Local::new(&dir.0).unwrap())
        .hooks(hooks.hooks());
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let id = SessionId::new();
    let p = ScriptedProvider::new().text("1").text("2").text("3");
    for texts in [&["a", "b"][..], &["c"]] {
        let rt = runtime(&p, &store);
        let s = rt.session(&agent, id.clone());
        for text in texts {
            say(&s, text).await;
        }
        s.compact(Arc::new(Fixed), None).await.unwrap();
    }
    assert_eq!(p.requests().len(), 3);
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "ran\n");
}
