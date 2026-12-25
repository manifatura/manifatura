//! The pieces of `manifatura-actions` composed as an app composes them, through public APIs
//! only: registration order, batches across restarts, crashes, inheritance and missing pieces.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use manifatura::actions::{
    self, Actions, Answer, ApprovalEvent, Approvals, Authorization, Authorize, CallKey, Found,
    Journal, JournalError, MemoryJournal, Recorded,
};
use manifatura::durable::{
    BatchKey, CallEntry, CallRecord, Durable, DurableApprovals, FileStorage, Gate, GateDecision,
    MemoryStorage, Resume, Resuming, Storage,
};
use manifatura::policy::{Context, Decided, Effect, Policy};
use manifatura::testing::{MemoryEnv, ScriptedProvider};
use manifatura::{
    Agent, Content, Entry, Error, Hooks, MemoryStore, Message, RECORD_VERSION, Record, Role,
    Runtime, SessionId, Store, Tool, ToolCall, ToolCx, ToolResult, hook, kit, new_id,
};
use serde_json::{Value, json};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("manifatura-composition-{prefix}-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A journal in memory that logs what `Actions` asks of it.
#[derive(Clone, Default)]
struct Logged {
    inner: Arc<MemoryJournal>,
    log: Arc<Mutex<Vec<String>>>,
}

impl Logged {
    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
    fn push(&self, line: String) {
        self.log.lock().unwrap().push(line);
    }
}

#[async_trait]
impl Journal for Logged {
    async fn lookup(&self, key: &CallKey, call: &ToolCall) -> Result<Found, JournalError> {
        let found = self.inner.lookup(key, call).await;
        let what = match &found {
            Ok(Found::New) => "new",
            Ok(Found::Completed(_)) => "completed",
            Ok(Found::Started(_)) => "started",
            Ok(Found::Changed) => "changed",
            Ok(_) => "other",
            Err(_) => "error",
        };
        self.push(format!(
            "{} lookup {} {} → {what}",
            key.session, call.name, call.input
        ));
        found
    }
    async fn start(&self, key: &CallKey, call: &ToolCall) -> Result<(), JournalError> {
        self.push(format!(
            "{} start {} {}",
            key.session, call.name, call.input
        ));
        self.inner.start(key, call).await
    }
    async fn record(
        &self,
        key: &CallKey,
        call: &ToolCall,
        r: &Recorded,
    ) -> Result<(), JournalError> {
        let outcome = match &r.outcome {
            Ok(result) => result.output.clone(),
            Err(failure) => format!("{failure:?}"),
        };
        self.push(format!("{} record {} → {outcome}", key.session, call.name));
        self.inner.record(key, call, r).await
    }
}

fn tool_results(history: &[Message]) -> Vec<(String, bool)> {
    history
        .iter()
        .flat_map(|m| m.content.clone())
        .filter_map(|c| match c {
            Content::ToolResult {
                output, is_error, ..
            } => Some((output, is_error)),
            _ => None,
        })
        .collect()
}

// Order independence.

#[derive(Clone, Copy, Debug)]
enum Part {
    Catalog,
    Repair,
    Policy,
    Approvals,
}

/// What one composition did with one `run_tool` call.
#[derive(Debug, PartialEq)]
struct Observed {
    /// What the approvals were asked about: the action's name and input.
    asked: Vec<(String, Value)>,
    journal: Vec<String>,
    /// The input of each run of the tool.
    runs: Vec<Value>,
    results: Vec<(String, bool)>,
    history: Vec<Message>,
}

async fn compose(order: &[Part]) -> Observed {
    let runs = Arc::new(Mutex::new(Vec::new()));
    let ran = runs.clone();
    let exec = Tool::new("exec", "Run a command.")
        .run_json(
            json!({
                "type": "object",
                "properties": {"cmd": {"type": "string"}, "timeout": {"type": "integer"}},
                "required": ["cmd", "timeout"],
            }),
            move |input: Value, _| {
                ran.lock().unwrap().push(input);
                async { Ok("ran") }
            },
        )
        .with_deferred(true);

    let approvals = Approvals::new();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let answering = {
        let (approvals, asked) = (approvals.clone(), asked.clone());
        let mut events = approvals.subscribe();
        tokio::spawn(async move {
            while let Ok(event) = events.recv().await {
                if let ApprovalEvent::Requested(r) = event {
                    asked
                        .lock()
                        .unwrap()
                        .push((r.action.name.clone(), r.action.input.clone()));
                    approvals.answer(&r.id, Answer::Allow);
                }
            }
        })
    };
    let policy = Policy::new().default(Effect::Ask);

    let mut agent = Agent::new("x").tool(exec);
    for part in order {
        agent = agent.hooks(match part {
            Part::Catalog => kit::catalog(),
            Part::Repair => kit::repair(),
            Part::Policy => policy.hooks(&approvals),
            Part::Approvals => approvals.ask_by(|a| a.name == "exec", actions::call_scope),
        });
    }
    let journal = Logged::default();
    let p = ScriptedProvider::new()
        .call(
            kit::CALL_TOOL,
            json!({"name": "exec", "input": {"cmd": "ls", "timeout": "30"}}),
        )
        .text("done");
    let rt = Runtime::builder()
        .provider(kit::CatalogProvider::new(p))
        .runner(Actions::new().journal(journal.clone()))
        .build();
    let s = rt.session(&agent, SessionId::from("s"));
    s.prompt("go").await.unwrap().wait().await.unwrap();
    answering.abort();

    let history = s.history().await.unwrap();
    Observed {
        asked: asked.lock().unwrap().clone(),
        journal: journal.log(),
        runs: runs.lock().unwrap().clone(),
        results: tool_results(&history),
        history,
    }
}

fn orders(parts: &[Part]) -> Vec<Vec<Part>> {
    if parts.len() <= 1 {
        return vec![parts.to_vec()];
    }
    let mut all = Vec::new();
    for i in 0..parts.len() {
        let mut rest = parts.to_vec();
        let first = rest.remove(i);
        for mut tail in orders(&rest) {
            tail.insert(0, first);
            all.push(tail);
        }
    }
    all
}

#[tokio::test(flavor = "multi_thread")]
async fn every_registration_order_runs_the_same_call_the_same_way() {
    let all = orders(&[Part::Catalog, Part::Repair, Part::Policy, Part::Approvals]);
    assert_eq!(all.len(), 24);
    let first = compose(&all[0]).await;
    // The call as it runs: unwrapped from `run_tool`, its input repaired.
    let call = json!({"cmd": "ls", "timeout": 30});
    assert_eq!(first.runs, std::slice::from_ref(&call));
    assert_eq!(
        first.asked,
        [
            ("exec".to_string(), call.clone()),
            ("exec".to_string(), call.clone())
        ]
    );
    assert_eq!(
        first.journal,
        [
            format!("s lookup exec {call} → new"),
            format!("s start exec {call}"),
            "s record exec → ran".to_string(),
        ]
    );
    assert_eq!(first.results, [("ran".to_string(), false)]);
    for order in &all[1..] {
        assert_eq!(compose(order).await, first, "{order:?}");
    }
}

// Batches, restarts and crashes, on files.

/// Runs `safe` again after a crash, and suspends the rest as `"interrupted"`.
fn retry_only(
    safe: &'static [&'static str],
) -> impl Fn(Resuming) -> std::future::Ready<Resume> + Send + Sync {
    move |r| {
        std::future::ready(match safe.contains(&r.call.name.as_str()) {
            true => Resume::RunAgain,
            false => Resume::Suspend {
                kind: "interrupted".into(),
                data: json!({ "input": r.call.input }),
            },
        })
    }
}

/// One process: storage opened from `dir`, durable as `Actions`' journal, its hooks, and an
/// `Authorize` hook that counts what it is asked about.
fn process(
    dir: &TempDir,
    store: &Arc<dyn Store>,
    p: &ScriptedProvider,
    safe: &'static [&'static str],
    asked: &Arc<AtomicUsize>,
) -> (Runtime, Arc<dyn Storage>) {
    let storage: Arc<dyn Storage> = Arc::new(FileStorage::open(&dir.0).unwrap());
    let durable = Durable::new(storage.clone(), None, retry_only(safe));
    let asked = asked.clone();
    let rt = Runtime::builder()
        .provider(p.clone())
        .store(store.clone())
        .runner(Actions::new().journal(durable.clone()))
        .hooks(durable.hooks())
        .hooks(Hooks::new().on(move |_: Authorize, _| {
            asked.fetch_add(1, Ordering::SeqCst);
            async { Authorization::Allow }
        }))
        .build();
    (rt, storage)
}

fn counting(name: &str, runs: &Arc<AtomicUsize>) -> Tool {
    let runs = runs.clone();
    Tool::new(name, "test tool").run_json(json!({"type": "object"}), move |_, cx: ToolCx| {
        let n = runs.fetch_add(1, Ordering::SeqCst) + 1;
        async move {
            cx.set_state("runs", n);
            Ok(format!("run {n}"))
        }
    })
}

/// The entry of each assistant message with tool calls in `id`, oldest first.
async fn batches(store: &Arc<dyn Store>, id: &SessionId) -> Vec<BatchKey> {
    store
        .load(id)
        .await
        .unwrap()
        .iter()
        .filter(|e| {
            matches!(&e.record, Record::Message { message } if message.role == Role::Assistant
                && message.content.iter().any(|c| matches!(c, Content::ToolCall { .. })))
        })
        .map(|e| BatchKey::new(id.clone(), &e.id))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_batch_is_kept_until_the_next_and_survives_a_restart_uncommitted() {
    let dir = TempDir::new("batches");
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let (asked, runs) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let agent = Agent::new("x").tool(counting("t", &runs));
    let id = SessionId::from("batches");

    let p = ScriptedProvider::new()
        .call("t", json!({"n": 1}))
        .text("one")
        .call("t", json!({"n": 2}))
        .text("two");
    let (rt, storage) = process(&dir, &store, &p, &[], &asked);
    let s = rt.session(&agent, id.clone());
    s.prompt("first").await.unwrap().wait().await.unwrap();
    let first = batches(&store, &id).await;
    assert_eq!(storage.load_batch(&first[0]).await.unwrap().len(), 1);

    // The next batch drops the committed one.
    s.prompt("second").await.unwrap().wait().await.unwrap();
    let both = batches(&store, &id).await;
    assert!(storage.load_batch(&both[0]).await.unwrap().is_empty());
    assert_eq!(storage.load_batch(&both[1]).await.unwrap().len(), 1);

    // A new process finds the last batch where the last one left it.
    let (_, reopened) = process(&dir, &store, &p, &[], &asked);
    assert_eq!(reopened.load_batch(&both[1]).await.unwrap().len(), 1);
}

/// A session whose process stopped at `kill` with the call `charge` in flight: the assistant's
/// call in `store`, and what `storage` had kept by then.
async fn killed(store: &Arc<dyn Store>, storage: &dyn Storage, kill: Kill) -> SessionId {
    let id = SessionId::new();
    let header = Entry::new(
        None,
        Record::Header {
            v: RECORD_VERSION,
            agent: "x".into(),
            lineage: None,
        },
    );
    let user = Entry::new(
        None,
        Record::Message {
            message: Message::user("bill the user"),
        },
    );
    let call = ToolCall {
        id: "c1".into(),
        name: "charge".into(),
        input: json!({"amount": 50}),
    };
    let assistant = Entry::new(
        Some(user.id.clone()),
        Record::Message {
            message: Message::new(
                Role::Assistant,
                vec![Content::ToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    input: call.input.clone(),
                }],
            ),
        },
    );
    let key = BatchKey::new(id.clone(), &assistant.id);
    store.append(&id, &[header, user, assistant]).await.unwrap();
    let record = match kill {
        Kill::BeforeStarted => None,
        Kill::AfterStarted | Kill::AfterTheRun => Some(CallRecord::Started),
        Kill::BeforeCommit => Some(CallRecord::Completed {
            result: ToolResult::ok("charged once"),
            state_writes: vec![("runs".into(), json!(1))],
            custom: vec![],
        }),
    };
    if let Some(record) = record {
        let entry = CallEntry::new(&call, record, None, 1);
        storage.record_call(&key, &call.id, entry).await.unwrap();
    }
    id
}

#[derive(Clone, Copy, Debug)]
enum Kill {
    BeforeStarted,
    AfterStarted,
    AfterTheRun,
    BeforeCommit,
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_process_resumes_from_each_point_a_crash_can_stop_at() {
    for kill in [
        Kill::BeforeStarted,
        Kill::AfterStarted,
        Kill::AfterTheRun,
        Kill::BeforeCommit,
    ] {
        let dir = TempDir::new("crash");
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let (asked, runs) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        // The process that stopped had run the call already.
        if matches!(kill, Kill::AfterTheRun | Kill::BeforeCommit) {
            runs.store(1, Ordering::SeqCst);
        }
        let storage = FileStorage::open(&dir.0).unwrap();
        let id = killed(&store, &storage, kill).await;
        drop(storage);

        let agent = Agent::new("x").tool(counting("charge", &runs));
        let p = ScriptedProvider::new().text("handled");
        let (rt, _) = process(&dir, &store, &p, &[], &asked);
        let s = rt.session(&agent, id);
        let outcome = s.resume().await.unwrap().wait().await.unwrap();
        let (asked, runs) = (asked.load(Ordering::SeqCst), runs.load(Ordering::SeqCst));
        match kill {
            // Never started: asked about and run, once.
            Kill::BeforeStarted => {
                assert_eq!(
                    outcome.into_reply().expect("replied").text,
                    "handled",
                    "{kill:?}"
                );
                assert_eq!((asked, runs), (1, 1), "{kill:?}");
            }
            // Started, maybe ran: not run again until someone says.
            Kill::AfterStarted | Kill::AfterTheRun => {
                let susp = outcome.into_suspended().expect("suspended");
                assert_eq!(susp.kind, "interrupted", "{kill:?}");
                let before = matches!(kill, Kill::AfterTheRun) as usize;
                assert_eq!((asked, runs), (0, before), "{kill:?}");
            }
            // Completed, not committed: replayed, neither asked about nor run again.
            Kill::BeforeCommit => {
                assert_eq!(
                    outcome.into_reply().expect("replied").text,
                    "handled",
                    "{kill:?}"
                );
                assert_eq!((asked, runs), (0, 1), "{kill:?}");
                let history = s.history().await.unwrap();
                assert_eq!(
                    tool_results(&history),
                    [("charged once".to_string(), false)]
                );
                assert_eq!(s.state::<usize>("runs").await.unwrap(), Some(1));
            }
        }
    }
}

// Inheritance.

#[tokio::test(flavor = "multi_thread")]
async fn a_subagent_uses_its_parents_env_and_runner() {
    let journal = Logged::default();
    let child = Agent::new("child").name("child").tool(
        Tool::new("where", "Where am I?")
            .run_json(json!({"type": "object"}), |_, cx: ToolCx| async move {
                Ok(cx.env().cwd().display().to_string())
            }),
    );
    let spawn = {
        let child = child.clone();
        Tool::new("spawn", "Start a subagent.").run_json(
            json!({"type": "object"}),
            move |_, cx: ToolCx| {
                let child = child.clone();
                async move {
                    let session = cx.child(&child, SessionId::from("kid"));
                    let reply = session
                        .prompt("where are you?")
                        .await
                        .map_err(|e| manifatura::ToolError::msg(e.to_string()))?
                        .wait()
                        .await
                        .map_err(|e| manifatura::ToolError::msg(e.to_string()))?;
                    Ok(reply.into_reply().map(|r| r.text).unwrap_or_default())
                }
            },
        )
    };
    let parent = Agent::new("parent")
        .tool(spawn)
        .env(MemoryEnv::new("/parent/home"))
        .runner(Actions::new().journal(journal.clone()));
    let p = ScriptedProvider::new()
        .call("spawn", json!({}))
        .call("where", json!({}))
        .text("in /parent/home")
        .text("done");
    let rt = Runtime::builder().provider(p).build();
    let s = rt.session(&parent, SessionId::from("mom"));
    s.prompt("go").await.unwrap().wait().await.unwrap();

    let kid = rt.session(&child, SessionId::from("kid"));
    let results = tool_results(&kid.history().await.unwrap());
    assert_eq!(results, [("/parent/home".to_string(), false)]);
    let log = journal.log();
    assert!(
        log.iter().any(|l| l.starts_with("mom start spawn")),
        "{log:?}"
    );
    assert!(
        log.iter().any(|l| l.starts_with("kid start where")),
        "{log:?}"
    );
}

// Missing pieces.

#[tokio::test(flavor = "multi_thread")]
async fn a_composition_missing_a_piece_refuses_to_run_calls() {
    let agent = Agent::new("x").tool(counting("t", &Arc::default()));
    let p = || ScriptedProvider::new().call("t", json!({})).text("ok");
    let storage: Arc<dyn Storage> = Arc::new(manifatura::durable::MemoryStorage::new());
    let durable = Durable::new(storage, None, retry_only(&[]));

    // Policy without `Actions`: its hooks would never be asked.
    let policy = Policy::new().default(Effect::Allow);
    let rt = Runtime::builder()
        .provider(p())
        .hooks(policy.hooks(&Approvals::new()))
        .build();
    let err = rt
        .session(&agent, SessionId::new())
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await;
    assert!(
        matches!(&err, Err(Error::Stopped(s)) if s.kind == "no_actions_runner"),
        "{err:?}"
    );

    // Durable's hooks with `Actions` keeping another journal.
    let rt = Runtime::builder()
        .provider(p())
        .runner(Actions::new().journal(MemoryJournal::new()))
        .hooks(durable.hooks())
        .build();
    let err = rt
        .session(&agent, SessionId::new())
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await;
    assert!(
        matches!(&err, Err(Error::Stopped(s)) if s.kind == "no_durable_journal"),
        "{err:?}"
    );

    // Durable as the journal brings its hooks: nothing is left to forget.
    let rt = Runtime::builder()
        .provider(p())
        .runner(Actions::new().journal(durable.clone()))
        .build();
    let outcome = rt
        .session(&agent, SessionId::new())
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await;
    assert_eq!(outcome.unwrap().into_reply().expect("replied").text, "ok");
}

/// Hooks that log the name of each hook point they run at.
fn hook_log(log: &Arc<Mutex<Vec<&'static str>>>) -> Hooks {
    let at = |name: &'static str| {
        let log = log.clone();
        move || log.lock().unwrap().push(name)
    };
    let (a, b, c, d, e) = (
        at("SessionStart"),
        at("Input"),
        at("TurnStart"),
        at("UnfinishedCalls"),
        at("Step"),
    );
    let (f, g, h, i, j) = (
        at("Request"),
        at("Response"),
        at("StepEnd"),
        at("ToolCall"),
        at("Authorize"),
    );
    let (k, l) = (at("ToolResult"), at("TurnEnd"));
    Hooks::new()
        .on(move |_: hook::SessionStart, _| {
            a();
            async {}
        })
        .on(move |i: hook::Input, _| {
            b();
            async move { Some(i) }
        })
        .on(move |_: hook::TurnStart, _| {
            c();
            async {}
        })
        .on(move |_: hook::UnfinishedCalls, _| {
            d();
            async { hook::UnfinishedDecision::Interrupt }
        })
        .on(move |s: hook::Step, _| {
            e();
            async move { s }
        })
        .on(move |r: hook::Request, _| {
            f();
            async move { r }
        })
        .on(move |r: hook::Response, _| {
            g();
            async move { r }
        })
        .on(move |_: hook::StepEnd, _| {
            h();
            async {}
        })
        .on(move |t: hook::ToolCall, _| {
            i();
            async move { t }
        })
        .on(move |_: Authorize, _| {
            j();
            async { Authorization::Allow }
        })
        .on(move |r: hook::ToolResult, _| {
            k();
            async move { r }
        })
        .on(move |_: hook::TurnEnd, _| {
            l();
            async { hook::Next::Done }
        })
}

/// What runs again when a session resumes a batch a crash cut off, as `docs/durable.md` says:
/// no `Input`; `SessionStart` and `TurnStart`; `durable.hooks()` answers `UnfinishedCalls`, so
/// later hooks aren't asked; `ToolCall` and `ToolResult` for the call, replayed or not;
/// `Authorize` only when it runs; then the turn goes on to the next model call.
#[tokio::test(flavor = "multi_thread")]
async fn which_hooks_run_again_on_resume() {
    let after = ["Step", "Request", "Response", "StepEnd", "TurnEnd"];
    for (kill, safe, call) in [
        // Completed before the crash: replayed.
        (Kill::BeforeCommit, &[][..], &["ToolCall", "ToolResult"][..]),
        // Started, safe to repeat: run again.
        (
            Kill::AfterStarted,
            &["charge"][..],
            &["ToolCall", "Authorize", "ToolResult"][..],
        ),
        // Never started: run.
        (
            Kill::BeforeStarted,
            &[][..],
            &["ToolCall", "Authorize", "ToolResult"][..],
        ),
    ] {
        let dir = TempDir::new("hooks");
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let storage = FileStorage::open(&dir.0).unwrap();
        let id = killed(&store, &storage, kill).await;
        drop(storage);
        let log = Arc::new(Mutex::new(Vec::new()));
        let runs = Arc::new(AtomicUsize::new(0));
        let agent = Agent::new("x")
            .tool(counting("charge", &runs))
            .hooks(hook_log(&log));
        let p = ScriptedProvider::new().text("handled");
        let (rt, _) = process(&dir, &store, &p, safe, &Arc::new(AtomicUsize::new(0)));
        rt.session(&agent, id)
            .resume()
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();
        let expected: Vec<&str> = ["SessionStart", "TurnStart"]
            .into_iter()
            .chain(call.iter().copied())
            .chain(after)
            .collect();
        assert_eq!(*log.lock().unwrap(), expected, "{kill:?}");
    }
}

// A policy asked through durable gates.

#[tokio::test(flavor = "multi_thread")]
async fn a_policy_behind_durable_gates_reports_each_decision_and_no_replay() {
    let policy = Policy::new()
        .default_for("read", Effect::Allow)
        .default_for("delete", Effect::Deny)
        .default(Effect::Ask);
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let durable = Durable::new(storage.clone(), None, |_| async { Resume::Replay });
    let p = policy.clone();
    let gate = Gate::new(move |action, cx| {
        let context = Context::new(cx.session_id()).agent(cx.agent_name());
        match p.decide(action, context).effect {
            Effect::Allow => GateDecision::Allow,
            Effect::Deny => GateDecision::Deny("denied".into()),
            Effect::Ask => GateDecision::Suspend {
                kind: "approval".into(),
                data: json!({}),
            },
        }
    });
    let seen = Arc::new(Mutex::new(Vec::new()));
    let decided = seen.clone();
    let tool = |name: &str| {
        Tool::new(name, "A tool.")
            .run_json(json!({"type": "object"}), |_, _| async { Ok("ran") })
            .with_sequential(true)
    };
    let agent = Agent::new("x")
        .tools([tool("read"), tool("delete"), tool("deploy")])
        .hooks(durable.hooks())
        .hooks(policy.report())
        .hooks(durable.gates([gate]))
        .on(move |d: Decided, _cx| {
            let what = (d.action.name.clone(), d.verdict.effect);
            decided.lock().unwrap().push(what);
            async {}
        });
    let rt = Runtime::builder()
        .provider(
            ScriptedProvider::new()
                .calls(&[
                    ("read", json!({})),
                    ("delete", json!({})),
                    ("deploy", json!({})),
                ])
                .text("done"),
        )
        .runner(Actions::new().journal(durable))
        .build();
    let s = rt.session(&agent, SessionId::from("s"));
    let turn = s.prompt("go").await.unwrap().wait().await.unwrap();
    let wait = turn.into_suspended().expect("deploy waits");
    let all = || std::mem::take(&mut *seen.lock().unwrap());
    let deploy = ("deploy".to_string(), Effect::Ask);
    let delete = ("delete".to_string(), Effect::Deny);
    assert_eq!(
        all(),
        [
            ("read".to_string(), Effect::Allow),
            delete.clone(),
            deploy.clone()
        ]
    );

    let token = wait.data["token"].as_str().unwrap();
    DurableApprovals::new(storage).allow(token).await.unwrap();
    let turn = s.resume().await.unwrap().wait().await.unwrap();
    assert_eq!(turn.into_reply().expect("replied").text, "done");
    // The finished read is replayed; what never ran is asked about again.
    assert_eq!(all(), [delete, deploy]);
}
