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
    Storage,
};
use manifatura::policy::{Effect, Policy, Resources};
use manifatura::store::JsonlStore;
use manifatura::{
    Agent, Content, Hooks, MemoryStore, Message, Record, Role, Runtime, SessionId, Store, Tool,
    ToolCx, TurnOutcome, new_id,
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
    let s = rt.session(agent, SessionId::from(id));
    s.prompt("go").await.unwrap().wait().await.unwrap()
}

async fn resume(rt: &Runtime, agent: &Agent, id: &str) -> TurnOutcome {
    let s = rt.session(agent, SessionId::from(id));
    s.resume().await.unwrap().wait().await.unwrap()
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
