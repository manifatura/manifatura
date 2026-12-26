//! One set of rules, whoever answers and whatever is kept: `Actions::new().authorize(…)` with
//! live approvals, a callback, or durable waits.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use manifatura::actions::{
    self, Action, Actions, Answer, ApprovalEvent, Approvals, Authorization, Authorize, Question,
    Request,
};
use manifatura::durable::{
    CallEntry, CallRecord, Durable, DurableActions, FileStorage, MemoryStorage, Recovery, Resume,
    Storage, VersionChange,
};
use manifatura::policy::{Effect, Policy, Resources};
use manifatura::store::JsonlStore;
use manifatura::{
    Agent, Content, Error, Hooks, MemoryStore, Message, Record, Role, Runtime, SessionId, Store,
    Tool, ToolCall, ToolCx, ToolOutcome, ToolRunner, TurnOutcome, new_id,
};
use manifatura_testing::ScriptedProvider;
use serde_json::{Value, json};

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("manifatura-composed-{}", new_id())))
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type Log = Arc<Mutex<Vec<String>>>;

fn tool(name: &'static str, log: &Log) -> Tool {
    let log = log.clone();
    Tool::new(name, "test").run_json(json!({"type": "object"}), move |_, _| {
        log.lock().unwrap().push(name.into());
        async move { Ok(format!("{name} ok")) }
    })
}

/// A tool that asks, while it runs, about following a redirect.
fn fetch(log: &Log) -> Tool {
    let log = log.clone();
    Tool::new("fetch", "test").run_json(json!({"type": "object"}), move |_, cx: ToolCx| {
        let log = log.clone();
        async move {
            let next = Action::new("redirect", json!({ "url": "https://other.dev" }));
            let answer = actions::authorize(&cx, next).await;
            log.lock().unwrap().push(format!("{answer:?}"));
            Ok("fetched")
        }
    })
}

fn agent(log: &Log) -> Agent {
    Agent::new("w").tools([
        tool("read", log),
        tool("exec_command", log),
        tool("deploy", log),
        fetch(log),
    ])
}

fn policy() -> Policy {
    Policy::new()
        .allow(["read", "fetch"])
        .ask(["exec_command", "redirect"])
        .deny(["deploy"])
        .default(Effect::Deny)
}

fn batch() -> ScriptedProvider {
    ScriptedProvider::new()
        .calls(&[
            ("read", json!({})),
            ("exec_command", json!({"cmd": "ls"})),
            ("deploy", json!({})),
        ])
        .text("done")
}

fn deny(name: &'static str) -> Hooks {
    Hooks::new().on(move |e: Authorize, _| async move {
        match e.action.name == name {
            true => Authorization::Deny("frozen".into()),
            false => Authorization::Allow,
        }
    })
}

/// Asks about every call, as its own kind of approval.
fn needs(kind: &'static str) -> Hooks {
    Hooks::new().on(move |e: Authorize, cx| async move {
        Authorization::ask(Question::new(Request::from_hook(&cx, e.action).reason(kind)).kind(kind))
    })
}

/// Answers every question with `answer`, keeping what was asked.
fn answering(answer: Answer) -> (Approvals, Arc<Mutex<Vec<Request>>>) {
    let (approvals, asked) = (Approvals::new(), Arc::new(Mutex::new(Vec::new())));
    let (a, l, mut events) = (approvals.clone(), asked.clone(), approvals.subscribe());
    tokio::spawn(async move {
        while let Ok(e) = events.recv().await {
            if let ApprovalEvent::Requested(r) = e {
                l.lock().unwrap().push(r.clone());
                a.answer(&r.id, answer.clone());
            }
        }
    });
    (approvals, asked)
}

fn build(p: ScriptedProvider, store: Arc<dyn Store>, actions: Actions) -> Runtime {
    Runtime::builder()
        .provider(p)
        .model("m")
        .store(store)
        .runner(actions)
        .build()
}

fn mem() -> Arc<dyn Store> {
    Arc::new(MemoryStore::new())
}

fn results(history: &[Message]) -> Vec<(String, bool)> {
    let content = history
        .iter()
        .filter(|m| m.role == Role::Tool)
        .flat_map(|m| &m.content);
    content
        .filter_map(|c| match c {
            Content::ToolResult {
                output, is_error, ..
            } => Some((output.clone(), *is_error)),
            _ => None,
        })
        .collect()
}

async fn prompt(rt: &Runtime, agent: &Agent, id: &str) -> TurnOutcome {
    turn(rt, agent, id, Some("go")).await
}

async fn resume(rt: &Runtime, agent: &Agent, id: &str) -> TurnOutcome {
    turn(rt, agent, id, None).await
}

/// One turn. A session dropped a moment ago lets go of its files in the background, so one
/// opened again on the same files may have to wait for it, as a new process would.
async fn turn(rt: &Runtime, agent: &Agent, id: &str, text: Option<&str>) -> TurnOutcome {
    for _ in 0..500 {
        let s = rt.session(agent, SessionId::from(id));
        let turn = match text {
            Some(text) => s.prompt(text).await,
            None => s.resume().await,
        };
        let out = match turn {
            Ok(turn) => turn.wait().await,
            Err(e) => Err(e),
        };
        match out {
            Err(Error::Store(e)) if e.is_conflict() => {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            out => return out.unwrap(),
        }
    }
    panic!("the session was never let go");
}

#[tokio::test]
async fn the_same_rules_ask_live_or_across_a_restart() {
    // Live.
    let log = Log::default();
    let (approvals, asked) = answering(Answer::Allow);
    let live = Actions::new().authorize(policy()).approvals(&approvals);
    let rt = build(batch(), mem(), live);
    assert!(matches!(
        prompt(&rt, &agent(&log), "s").await,
        TurnOutcome::Replied(_)
    ));
    assert_eq!(*log.lock().unwrap(), ["read", "exec_command"]);
    assert_eq!(asked.lock().unwrap().len(), 1);

    // Durable: one line differs. Files, and each process opens them again.
    let (dir, log) = (TempDir::new(), Log::default());
    let process = |p| {
        let durable = Durable::from(FileStorage::open(dir.0.join("durable")).unwrap());
        let store = Arc::new(JsonlStore::new(dir.0.join("sessions")).unwrap());
        let actions = Actions::new().authorize(policy()).durable(durable.clone());
        (build(p, store, actions), durable.approvals())
    };
    let wait = {
        let (rt, _) = process(batch());
        prompt(&rt, &agent(&log), "s")
            .await
            .into_suspended()
            .unwrap()
    };
    assert_eq!(wait.kind, "approval");
    let (rt, approvals) = process(ScriptedProvider::new().text("done"));
    // Unanswered, it waits still.
    let again = resume(&rt, &agent(&log), "s")
        .await
        .into_suspended()
        .unwrap();
    assert_eq!(again.data["token"], wait.data["token"]);
    approvals
        .allow(wait.data["token"].as_str().unwrap())
        .await
        .unwrap();
    assert!(matches!(
        resume(&rt, &agent(&log), "s").await,
        TurnOutcome::Replied(_)
    ));
    assert_eq!(*log.lock().unwrap(), ["read", "exec_command"]);
}

#[tokio::test]
async fn nobody_is_asked_about_what_another_rule_refuses() {
    // Whichever comes first, in `Actions` or on the agent.
    for order in 0..3 {
        let log = Log::default();
        let (approvals, asked) = answering(Answer::Allow);
        let (mut a, mut ag) = (Actions::new().approvals(&approvals), agent(&log));
        a = match order {
            0 => a.authorize(policy()).authorize(deny("exec_command")),
            1 => a.authorize(deny("exec_command")).authorize(policy()),
            _ => a.authorize(policy()),
        };
        if order == 2 {
            ag = ag.hooks(deny("exec_command"));
        }
        prompt(&build(batch(), mem(), a), &ag, "s").await;
        assert!(asked.lock().unwrap().is_empty(), "order {order}");
        assert_eq!(*log.lock().unwrap(), ["read"], "order {order}");
    }
}

#[tokio::test]
async fn a_later_allow_never_drops_an_ask() {
    let log = Log::default();
    let (approvals, asked) = answering(Answer::Deny(Some("no".into())));
    let allow = || Hooks::new().on(|_: Authorize, _| async { Authorization::Allow });
    let a = Actions::new()
        .authorize(allow())
        .authorize(policy())
        .authorize(allow())
        .approvals(&approvals);
    let rt = build(batch(), mem(), a);
    prompt(&rt, &agent(&log), "s").await;
    assert_eq!(asked.lock().unwrap().len(), 1);
    assert_eq!(*log.lock().unwrap(), ["read"]);
}

#[tokio::test]
async fn each_kind_is_asked_once_live_and_durable() {
    let rules = |a: Actions| {
        a.authorize(needs("team"))
            .authorize(needs("production"))
            .authorize(needs("team"))
    };
    let call = || ScriptedProvider::new().call("read", json!({})).text("done");

    let log = Log::default();
    let (approvals, asked) = answering(Answer::Allow);
    let rt = build(call(), mem(), rules(Actions::new()).approvals(&approvals));
    prompt(&rt, &agent(&log), "s").await;
    let reasons: Vec<_> = asked
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.reason.clone().unwrap())
        .collect();
    assert_eq!(reasons, ["team; team", "production"]);

    let log = Log::default();
    let durable = Durable::from(MemoryStorage::new());
    let rt = build(
        call(),
        mem(),
        rules(Actions::new()).durable(durable.clone()),
    );
    let mut out = prompt(&rt, &agent(&log), "s").await;
    for kind in ["team", "production"] {
        let wait = out.into_suspended().unwrap();
        assert_eq!(wait.kind, kind);
        assert!(log.lock().unwrap().is_empty());
        durable
            .approvals()
            .allow(wait.data["token"].as_str().unwrap())
            .await
            .unwrap();
        out = resume(&rt, &agent(&log), "s").await;
    }
    assert!(matches!(out, TurnOutcome::Replied(_)));
    assert_eq!(*log.lock().unwrap(), ["read"]);
}

#[tokio::test]
async fn what_a_running_tool_asks_goes_the_same_way() {
    let call = || {
        ScriptedProvider::new()
            .call("fetch", json!({}))
            .text("done")
    };
    let run = async |a: Actions| {
        let log = Log::default();
        let out = prompt(
            &build(call(), mem(), a.authorize(policy())),
            &agent(&log),
            "s",
        )
        .await;
        assert!(matches!(out, TurnOutcome::Replied(_)), "{out:?}");
        log.lock().unwrap()[0].clone()
    };
    let (approvals, asked) = answering(Answer::Allow);
    assert_eq!(run(Actions::new().approvals(&approvals)).await, "Allow");
    assert_eq!(asked.lock().unwrap()[0].action.name, "redirect");
    let durable = run(Actions::new().durable(MemoryStorage::new())).await;
    assert!(
        durable.contains("nobody can be asked while a tool runs"),
        "{durable}"
    );
    let none = run(Actions::new()).await;
    assert!(none.contains("nobody to ask"), "{none}");
}

#[tokio::test]
async fn always_and_grants_reach_the_policy() {
    let twice = || {
        let call = |cmd: &str| ("exec_command", json!({ "cmd": cmd }));
        ScriptedProvider::new()
            .calls(&[call("git commit -m a")])
            .calls(&[call("git commit -m a")])
            .calls(&[call("git commit -m b")])
            .text("done")
    };
    let run = async |answer: Answer| {
        let (log, saved) = (Log::default(), Log::default());
        let (approvals, asked) = answering(answer);
        let s = saved.clone();
        let policy = Policy::new()
            .resources("exec_command", Resources::shell("cmd"))
            .on_grant(move |rule, _| s.lock().unwrap().push(rule.to_string()));
        let store = mem();
        let a = Actions::new().authorize(policy).approvals(&approvals);
        prompt(&build(twice(), store.clone(), a), &agent(&log), "s").await;
        assert_eq!(log.lock().unwrap().len(), 3);
        let entries = store.load(&SessionId::from("s")).await.unwrap();
        let recorded = entries
            .iter()
            .filter(|e| matches!(&e.record, Record::Custom { kind, .. } if kind == "approval"))
            .count();
        let asked = asked.lock().unwrap().len();
        assert_eq!(recorded, asked);
        (asked, saved.lock().unwrap().clone())
    };
    assert_eq!(run(Answer::Allow).await, (3, vec![]));
    // The same command again isn't asked about; another one is.
    assert_eq!(run(Answer::AllowAlways).await, (2, vec![]));
    let granted = vec!["exec_command(git commit)".to_string()];
    assert_eq!(run(Answer::AllowAndRemember).await, (1, granted));
}

#[tokio::test]
async fn questions_with_nobody_to_ask_wait_visibly() {
    let log = Log::default();
    let rt = build(batch(), mem(), Actions::new().authorize(policy()));
    let wait = prompt(&rt, &agent(&log), "s")
        .await
        .into_suspended()
        .unwrap();
    assert_eq!(wait.kind, "no_approver");
    assert_eq!(*log.lock().unwrap(), ["read"]);
}

#[tokio::test]
async fn a_callback_answers_and_a_durable_journal_goes_with_live_approvals() {
    let log = Log::default();
    let a = Actions::new()
        .authorize(policy())
        .journal(Durable::from(MemoryStorage::new()))
        .on_approval(|r| async move {
            assert_eq!(r.action.name, "exec_command");
            Answer::Allow
        });
    let out = prompt(&build(batch(), mem(), a), &agent(&log), "s").await;
    assert!(matches!(out, TurnOutcome::Replied(_)), "{out:?}");
    assert_eq!(*log.lock().unwrap(), ["read", "exec_command"]);
}

#[tokio::test]
async fn an_agents_own_runner_and_a_child_session_bring_everything() {
    let log = Log::default();
    let durable = Durable::from(MemoryStorage::new());
    let actions = Actions::new().authorize(policy()).durable(durable);
    // Set on the agent: nothing on the runtime.
    let rt = Runtime::builder().provider(batch()).model("m").build();
    let out = prompt(&rt, &agent(&log).runner(actions.clone()), "s").await;
    assert_eq!(out.into_suspended().unwrap().kind, "approval");
    assert_eq!(*log.lock().unwrap(), ["read"]);

    // A child runs with its parent's.
    let (log, kinds) = (Log::default(), Log::default());
    let (kid, k) = (agent(&log), kinds.clone());
    let spawn =
        Tool::new("spawn", "test").run_json(json!({"type": "object"}), move |_, cx: ToolCx| {
            let (kid, k) = (kid.clone(), k.clone());
            async move {
                let s = cx.child(&kid, SessionId::from("kid"));
                let out = s.prompt("go").await.unwrap().wait().await.unwrap();
                k.lock().unwrap().push(out.into_suspended().unwrap().kind);
                Ok("spawned")
            }
        });
    let p = ScriptedProvider::new()
        .call("spawn", json!({}))
        .call("exec_command", json!({}))
        .text("done");
    let mum = Agent::new("mum").tool(spawn).runner(
        Actions::new()
            .authorize(policy().allow(["spawn"]))
            .durable(MemoryStorage::new()),
    );
    let rt = Runtime::builder().provider(p).model("m").build();
    prompt(&rt, &mum, "mum").await;
    assert_eq!(*kinds.lock().unwrap(), ["approval"]);
    assert!(log.lock().unwrap().is_empty());
}

/// A session whose one `name` call is kept at `record`, under version 1.
async fn kept(name: &str, record: CallRecord, starts: u32) -> (Arc<dyn Store>, Arc<dyn Storage>) {
    let (store, storage) = (mem(), Arc::new(MemoryStorage::new()) as Arc<dyn Storage>);
    let log = Log::default();
    let p = ScriptedProvider::new().call(name, json!({}));
    let a = Actions::new()
        .authorize(needs("x"))
        .durable(storage.clone());
    prompt(&build(p, store.clone(), a), &agent(&log), "s")
        .await
        .into_suspended()
        .unwrap();
    let wait = storage.list_waiting(None).await.unwrap().remove(0);
    let key = manifatura::durable::BatchKey::new(wait.session, wait.message_entry);
    let call = manifatura::ToolCall {
        id: wait.call_id,
        name: name.into(),
        input: json!({}),
    };
    let entry = CallEntry::new(&call, record, Some("1".into()), starts);
    storage.record_call(&key, &call.id, entry).await.unwrap();
    (store, storage)
}

#[tokio::test]
async fn recovery_replays_what_finished_and_repeats_only_what_it_names() {
    let recovery = || {
        Recovery::new()
            .retry(["read"])
            .max_starts(3)
            .reconcile("deploy", |r| async move {
                match r.starts {
                    1 => Resume::Answer(manifatura::actions::Recorded::new(Ok(
                        manifatura::ToolResult::ok("found it"),
                    ))),
                    _ => Resume::RunAgain,
                }
            })
    };
    let run = async |name: &str, record: CallRecord, starts: u32| {
        let (store, storage) = kept(name, record, starts).await;
        let log = Log::default();
        // Version 2 resumes what version 1 left.
        let durable = Durable::from(storage).version("2").recovery(recovery());
        let p = ScriptedProvider::new().text("done");
        let rt = build(p, store, Actions::new().durable(durable));
        let out = resume(&rt, &agent(&log), "s").await;
        let s = rt.session(&agent(&log), SessionId::from("s"));
        let told = results(&s.history().await.unwrap());
        let ran = log.lock().unwrap().len();
        (
            ran,
            out.into_suspended().map(|s| s.kind),
            told.first().map(|r| r.0.clone()),
        )
    };
    let done = || CallRecord::Completed {
        result: manifatura::ToolResult::ok("before"),
        state_writes: Vec::new(),
        custom: Vec::<(String, Value)>::new(),
    };
    let interrupted = Some("interrupted".to_string());
    // Finished under other code: replayed, whether it could be retried or not.
    for name in ["read", "exec_command", "deploy"] {
        assert_eq!(
            run(name, done(), 1).await,
            (0, None, Some("before".into())),
            "{name}"
        );
    }
    assert_eq!(
        run("read", CallRecord::Started, 2).await,
        (1, None, Some("read ok".into()))
    );
    assert_eq!(
        run("read", CallRecord::Started, 3).await,
        (0, interrupted.clone(), None)
    );
    assert_eq!(
        run("exec_command", CallRecord::Started, 1).await,
        (0, interrupted, None)
    );
    assert_eq!(
        run("deploy", CallRecord::Started, 1).await,
        (0, None, Some("found it".into()))
    );
}

// Answers given while a call waited.

fn token(out: TurnOutcome) -> String {
    let wait = out.into_suspended().expect("waits");
    wait.data["token"].as_str().unwrap().to_string()
}

/// `Actions` with someone at a prompt, over what `storage` keeps: a session that waited in a
/// process with nobody there, opened on a screen.
fn on_screen(rules: impl Into<Hooks>, storage: &MemoryStorage, approvals: &Approvals) -> Actions {
    Actions::new()
        .authorize(rules)
        .approvals(approvals)
        .journal(Durable::from(storage.clone()))
}

#[tokio::test]
async fn an_answer_given_while_a_call_waited_holds_on_the_screen() {
    let (log, store, storage) = (Log::default(), mem(), MemoryStorage::new());
    let p = ScriptedProvider::new().call("read", json!({})).text("done");
    let durable = Durable::from(storage.clone());
    let kinds = || needs("team").and(needs("production"));
    let headless = Actions::new().authorize(kinds()).durable(durable.clone());
    let out = prompt(
        &build(p.clone(), store.clone(), headless),
        &agent(&log),
        "s",
    )
    .await;
    durable.approvals().allow(&token(out)).await.unwrap();

    // The kind answered isn't asked again; the other one is.
    let (approvals, asked) = answering(Answer::Allow);
    let rt = build(p, store, on_screen(kinds(), &storage, &approvals));
    let out = resume(&rt, &agent(&log), "s").await;
    assert!(matches!(out, TurnOutcome::Replied(_)), "{out:?}");
    let reasons: Vec<_> = asked
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.reason.clone())
        .collect();
    assert_eq!(reasons, [Some("production".to_string())]);
    assert_eq!(*log.lock().unwrap(), ["read"]);
}

#[tokio::test]
async fn a_rule_that_refuses_now_wins_over_a_kept_answer_on_the_screen() {
    let (log, store, storage) = (Log::default(), mem(), MemoryStorage::new());
    let p = ScriptedProvider::new().call("read", json!({})).text("done");
    let durable = Durable::from(storage.clone());
    let headless = Actions::new()
        .authorize(needs("team"))
        .durable(durable.clone());
    let out = prompt(
        &build(p.clone(), store.clone(), headless),
        &agent(&log),
        "s",
    )
    .await;
    durable.approvals().allow(&token(out)).await.unwrap();

    let (approvals, asked) = answering(Answer::Allow);
    let rules = needs("team").and(deny("read"));
    let rt = build(p, store, on_screen(rules, &storage, &approvals));
    resume(&rt, &agent(&log), "s").await;
    assert!(asked.lock().unwrap().is_empty());
    assert!(log.lock().unwrap().is_empty());
}

/// How a person answers a wait.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Say {
    Once,
    Always,
    Remember,
    RememberIn(&'static str),
}

async fn say(durable: &Durable, token: &str, how: Say) {
    let a = durable.approvals();
    let answered = match how {
        Say::Once => a.allow(token).await,
        Say::Always => a.allow_always(token).await,
        Say::Remember => a.allow_and_remember(token).await,
        Say::RememberIn(place) => a.allow_and_remember_in(token, place).await,
    };
    answered.unwrap();
}

/// A policy deciding commands by what they run, and the rules it was granted, with their places.
fn shell_policy() -> (Policy, Log) {
    let saved = Log::default();
    let s = saved.clone();
    let policy = Policy::new()
        .resources("exec_command", Resources::shell("cmd"))
        .grant_in("here", "project")
        .grant_in("everywhere", "user")
        .on_grant(move |rule, place| s.lock().unwrap().push(format!("{rule} {place:?}")));
    (policy, saved)
}

fn commit(message: &str) -> (&'static str, Value) {
    (
        "exec_command",
        json!({ "cmd": format!("git commit -m {message}") }),
    )
}

/// How often `how` leaves the agent waiting over three commands, two of them the same, with
/// every resume in a new process on files; and what was granted.
async fn waits_for(how: Say) -> (usize, Vec<String>) {
    let (dir, log) = (TempDir::new(), Log::default());
    let p = ScriptedProvider::new()
        .calls(&[commit("a")])
        .calls(&[commit("a")])
        .calls(&[commit("b")])
        .text("done");
    let mut granted = Vec::new();
    let mut waits = 0;
    let mut out = None;
    loop {
        let (policy, saved) = shell_policy();
        // What the app saved is loaded by the next process.
        let policy = match granted.is_empty() {
            true => policy,
            false => policy.rule("exec_command(git commit)".parse().unwrap(), Effect::Allow),
        };
        let durable = Durable::from(FileStorage::open(dir.0.join("calls")).unwrap());
        let store: Arc<dyn Store> = Arc::new(JsonlStore::new(dir.0.join("sessions")).unwrap());
        let a = Actions::new().authorize(policy).durable(durable.clone());
        let rt = build(p.clone(), store, a);
        let now = match out.take() {
            None => prompt(&rt, &agent(&log), "s").await,
            Some(()) => resume(&rt, &agent(&log), "s").await,
        };
        granted.extend(saved.lock().unwrap().clone());
        if matches!(now, TurnOutcome::Replied(_)) {
            break;
        }
        waits += 1;
        say(&durable, &token(now), how).await;
        out = Some(());
    }
    assert_eq!(log.lock().unwrap().len(), 3, "{how:?}");
    (waits, granted)
}

#[tokio::test]
async fn a_kept_answer_can_hold_for_the_session_or_grant_a_rule() {
    assert_eq!(waits_for(Say::Once).await, (3, vec![]));
    // The same command again isn't asked about, in another process too; another one is.
    assert_eq!(waits_for(Say::Always).await, (2, vec![]));
    let granted = |place: &str| vec![format!("exec_command(git commit) Some({place:?})")];
    assert_eq!(waits_for(Say::Remember).await, (1, granted("here")));
    assert_eq!(
        waits_for(Say::RememberIn("everywhere")).await,
        (1, granted("everywhere"))
    );
}

#[tokio::test]
async fn a_kept_answer_never_grants_more_than_it_was_shown() {
    let run = async |how: Say, ran: usize, later: fn(Policy) -> Hooks| {
        let (log, store) = (Log::default(), mem());
        let p = ScriptedProvider::new()
            .calls(&[commit("a")])
            .calls(&[commit("a")])
            .text("done");
        let durable = Durable::from(MemoryStorage::new());
        let (policy, _) = shell_policy();
        let a = Actions::new().authorize(policy).durable(durable.clone());
        let out = prompt(&build(p.clone(), store.clone(), a), &agent(&log), "s").await;
        say(&durable, &token(out), how).await;
        // The rules changed while the call waited.
        let (policy, saved) = shell_policy();
        let a = Actions::new().authorize(later(policy)).durable(durable);
        let out = resume(&build(p, store, a), &agent(&log), "s").await;
        // Allowed at most that once, and asked about again.
        assert!(out.into_suspended().is_some(), "{how:?}");
        assert_eq!(log.lock().unwrap().len(), ran, "{how:?}");
        assert!(saved.lock().unwrap().is_empty(), "{how:?}");
    };
    // The same question, with another grant than the one shown.
    run(Say::Remember, 1, |p| {
        p.resources("exec_command", Resources::glob("cmd")).hooks()
    })
    .await;
    // "Always" now means the whole tool, not the command shown: another question.
    run(Say::Always, 0, |_| actions::ask(["exec_command"])).await;
    // Two rules ask as one question, which offers no grant: another one too.
    run(Say::Remember, 0, |p| {
        actions::ask(["exec_command"]).and(p.hooks())
    })
    .await;
}

#[tokio::test]
async fn always_for_one_kind_is_kept_until_every_kind_is_answered() {
    let (log, store) = (Log::default(), mem());
    let p = ScriptedProvider::new()
        .calls(&[commit("a")])
        .calls(&[commit("a")])
        .text("done");
    let durable = Durable::from(MemoryStorage::new());
    let (policy, _) = shell_policy();
    let rules = policy.hooks().and(needs("production"));
    let a = Actions::new().authorize(rules).durable(durable.clone());
    let rt = build(p, store, a);
    let mut out = prompt(&rt, &agent(&log), "s").await;
    let mut kinds = Vec::new();
    while let TurnOutcome::Suspended(wait) = out {
        kinds.push(wait.kind.clone());
        let how = match wait.kind.as_str() {
            "approval" => Say::Always,
            _ => Say::Once,
        };
        say(&durable, wait.data["token"].as_str().unwrap(), how).await;
        out = resume(&rt, &agent(&log), "s").await;
    }
    assert_eq!(kinds, ["approval", "production", "production"]);
}

/// Rules asking for the same kind of approval, each with a reason of its own.
fn because(reason: &'static str) -> Hooks {
    Hooks::new().on(move |e: Authorize, cx| async move {
        Authorization::ask(Question::new(
            Request::from_hook(&cx, e.action).reason(reason),
        ))
    })
}

/// A session whose process stopped with `exec_command` running, after it was approved as
/// `rules` ask through `actions`.
async fn stopped_running(actions: Actions, storage: &Arc<dyn Storage>) -> Arc<dyn Store> {
    let store = mem();
    let p = ScriptedProvider::new().call("exec_command", json!({}));
    let started = Arc::new(tokio::sync::Notify::new());
    let s = started.clone();
    let never = Tool::new("exec_command", "test").run_json(json!({"type": "object"}), {
        move |_, _| {
            s.notify_one();
            std::future::pending::<Result<&str, manifatura::ToolError>>()
        }
    });
    let rt = build(p, store.clone(), actions);
    let agent = Agent::new("w").tool(never);
    let session = rt.session(&agent, SessionId::from("s"));
    let turn = session.prompt("go").await.unwrap();
    let waited = async {
        if let Some(wait) = turn.wait().await.unwrap().into_suspended() {
            let approvals = manifatura::durable::DurableApprovals::new(storage.clone());
            let token = wait.data["token"].as_str().unwrap();
            approvals.allow(token).await.unwrap();
            let _ = session.resume().await.unwrap().wait().await;
        }
    };
    tokio::select! {
        _ = started.notified() => {}
        _ = waited => panic!("the call never ran"),
    }
    // What a stopped process leaves: the call marked started, and nothing in its session after
    // the message that made it.
    let entries = store.load(&SessionId::from("s")).await.unwrap();
    let kept = mem();
    let call = entries.iter().rposition(
        |e| matches!(&e.record, Record::Message { message } if message.role == Role::Assistant),
    );
    let left = &entries[..=call.unwrap()];
    kept.append(&SessionId::from("s"), left).await.unwrap();
    kept
}

#[tokio::test]
async fn allowing_an_interrupted_call_covers_only_what_it_was_approved_for() {
    for live in [false, true] {
        let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
        let with = |rules: Hooks| {
            let durable = Durable::from(storage.clone());
            let a = Actions::new().authorize(rules);
            match live {
                true => a.on_approval(|_| async { Answer::Allow }).journal(durable),
                false => a.durable(durable),
            }
        };
        let store = stopped_running(with(because("team")), &storage).await;
        let durable = Durable::from(storage.clone());
        let log = Log::default();
        let p = ScriptedProvider::new().text("done");

        // From here, whoever answers does it from storage.
        let rules = || because("team").and(because("compliance"));
        let rt = |rules| {
            let a = Actions::new().authorize(rules).durable(durable.clone());
            build(p.clone(), store.clone(), a)
        };
        let wait = resume(&rt(rules()), &agent(&log), "s").await;
        let wait = wait.into_suspended().unwrap();
        assert_eq!(wait.kind, "interrupted", "live: {live}");
        say(&durable, wait.data["token"].as_str().unwrap(), Say::Once).await;

        // A rule added since it started asks, and the call doesn't run until it is answered.
        let wait = resume(&rt(rules()), &agent(&log), "s").await;
        let wait = wait.into_suspended().expect("nobody was asked that");
        assert_eq!(wait.data["data"]["reason"], "team; compliance");
        assert!(log.lock().unwrap().is_empty(), "live: {live}");
        // With the rule it was approved under, it runs, and isn't asked about twice.
        say(&durable, wait.data["token"].as_str().unwrap(), Say::Once).await;
        let out = resume(&rt(rules()), &agent(&log), "s").await;
        assert!(matches!(out, TurnOutcome::Replied(_)), "{out:?}");
        assert_eq!(*log.lock().unwrap(), ["exec_command"]);
    }
}

#[tokio::test]
async fn an_interrupted_call_allowed_under_the_same_rules_is_not_asked_about_again() {
    for live in [false, true] {
        let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
        let durable = Durable::from(storage.clone());
        let a = Actions::new().authorize(because("team").and(needs("production")));
        let first = match live {
            true => a
                .clone()
                .on_approval(|_| async { Answer::Allow })
                .journal(durable.clone()),
            // Two kinds would wait one after the other: one is enough here.
            false => Actions::new()
                .authorize(because("team"))
                .durable(durable.clone()),
        };
        let rules = match live {
            true => a,
            false => Actions::new().authorize(because("team")),
        };
        let store = stopped_running(first, &storage).await;
        let log = Log::default();
        // The model then makes the same call again.
        let p = ScriptedProvider::new()
            .call("exec_command", json!({}))
            .text("done");
        let rt = build(p, store, rules.durable(durable.clone()));
        let wait = resume(&rt, &agent(&log), "s").await;
        // "Always" for an interrupted call runs it, and grants nothing more.
        say(&durable, &token(wait), Say::Always).await;
        let out = resume(&rt, &agent(&log), "s").await;
        assert_eq!(out.into_suspended().unwrap().kind, "approval");
        assert_eq!(*log.lock().unwrap(), ["exec_command"]);
    }
}

#[tokio::test]
async fn a_rule_added_while_a_call_waits_is_asked_about() {
    let (log, store) = (Log::default(), mem());
    let p = ScriptedProvider::new().call("read", json!({})).text("done");
    let durable = Durable::from(MemoryStorage::new());
    let rt = |rules: Hooks| {
        let a = Actions::new().authorize(rules).durable(durable.clone());
        build(p.clone(), store.clone(), a)
    };
    let out = prompt(&rt(because("team")), &agent(&log), "s").await;
    say(&durable, &token(out), Say::Once).await;
    // The same kind of approval, so it was once taken for the one given.
    let rules = || because("team").and(because("compliance"));
    let wait = resume(&rt(rules()), &agent(&log), "s").await;
    let wait = wait.into_suspended().expect("nobody was asked that");
    assert_eq!(wait.data["data"]["reason"], "team; compliance");
    assert!(log.lock().unwrap().is_empty());
    say(&durable, wait.data["token"].as_str().unwrap(), Say::Once).await;
    let out = resume(&rt(rules()), &agent(&log), "s").await;
    assert!(matches!(out, TurnOutcome::Replied(_)), "{out:?}");
    assert_eq!(*log.lock().unwrap(), ["read"]);
}

// Runners.

/// A runner that counts the calls going through the one inside it.
struct Counted<R>(R, Arc<Mutex<usize>>);

#[async_trait::async_trait]
impl<R: ToolRunner> ToolRunner for Counted<R> {
    async fn run(&self, call: &ToolCall, tool: &Tool, cx: ToolCx) -> ToolOutcome {
        *self.1.lock().unwrap() += 1;
        self.0.run(call, tool, cx).await
    }
    fn hooks(&self) -> Hooks {
        self.0.hooks()
    }
    fn inner(&self) -> Option<&dyn manifatura::AnyRunner> {
        Some(&self.0)
    }
}

#[tokio::test]
async fn a_wrapped_runner_keeps_its_rules_waits_and_recovery() {
    let (log, store, seen) = (Log::default(), mem(), Arc::new(Mutex::new(0)));
    let durable = Durable::from(MemoryStorage::new());
    let process = |p: ScriptedProvider| {
        let actions = Actions::new().authorize(policy()).durable(durable.clone());
        // Found through more than one.
        let runner = Counted(Counted(actions, seen.clone()), Arc::default());
        Runtime::builder()
            .provider(p)
            .model("m")
            .store(store.clone())
            .runner(runner)
            .build()
    };
    let wait = prompt(&process(batch()), &agent(&log), "s").await;
    say(&durable, &token(wait), Say::Once).await;
    let rt = process(ScriptedProvider::new().text("done"));
    let out = resume(&rt, &agent(&log), "s").await;
    assert!(matches!(out, TurnOutcome::Replied(_)), "{out:?}");
    assert_eq!(*log.lock().unwrap(), ["read", "exec_command"]);
    assert!(*seen.lock().unwrap() >= 3);
}

#[tokio::test]
async fn rules_on_the_runtime_hold_for_an_agent_with_its_own_runner() {
    let read = || ScriptedProvider::new().call("read", json!({})).text("done");
    let run = async |rt: manifatura::RuntimeBuilder| {
        let log = Log::default();
        let own = agent(&log).runner(Actions::new());
        prompt(&rt.provider(read()).model("m").build(), &own, "s").await;
        log.lock().unwrap().len()
    };
    let on_runtime = Runtime::builder()
        .hooks(deny("read"))
        .runner(Actions::new());
    assert_eq!(run(on_runtime).await, 0);
    let on_the_runner = Runtime::builder().runner(Actions::new().authorize(deny("read")));
    assert_eq!(run(on_the_runner).await, 1, "replaced, rules and all");
}

#[tokio::test]
async fn whoever_is_set_last_answers() {
    let run = async |compose: fn(Actions, &Approvals) -> Actions| {
        let (approvals, asked) = answering(Answer::Allow);
        let a = compose(Actions::new().authorize(policy()), &approvals);
        let out = prompt(&build(batch(), mem(), a), &agent(&Log::default()), "s").await;
        let asked = asked.lock().unwrap().len();
        (out.into_suspended().map(|w| w.kind), asked)
    };
    let live_last = run(|a, live| a.durable(MemoryStorage::new()).approvals(live)).await;
    assert_eq!(live_last, (None, 1));
    let durable_last = run(|a, live| a.approvals(live).durable(MemoryStorage::new())).await;
    assert_eq!(durable_last, (Some("approval".into()), 0));
}

#[tokio::test]
async fn a_version_change_can_send_finished_calls_through_recovery() {
    let finished = || CallRecord::Completed {
        result: manifatura::ToolResult::ok("old"),
        state_writes: Vec::new(),
        custom: Vec::new(),
    };
    // `kept` records it under version 1.
    let run = async |version: &str, recovery: Recovery| {
        let (store, storage) = kept("exec_command", finished(), 1).await;
        let log = Log::default();
        let d = Durable::from(storage).version(version).recovery(recovery);
        let p = ScriptedProvider::new().text("done");
        let rt = build(p, store, Actions::new().durable(d));
        let out = resume(&rt, &agent(&log), "s").await;
        let ran = log.lock().unwrap().len();
        (out.into_suspended().map(|w| w.kind), ran)
    };
    let recover = || Recovery::new().on_version_change(VersionChange::Recover);
    assert_eq!(run("2", Recovery::new()).await, (None, 0), "the default");
    assert_eq!(run("1", recover()).await, (None, 0), "the same version");
    let waits = (Some("changed_version".to_string()), 0);
    assert_eq!(run("2", recover()).await, waits);
    assert_eq!(run("2", recover().retry(["exec_command"])).await, (None, 1));
    let found = recover().reconcile("exec_command", |r| async move {
        assert!(r.finished);
        Resume::Replay
    });
    assert_eq!(run("2", found).await, (None, 0), "it still holds");
}
