//! How `Actions` runs calls: the order of its steps, the `Authorize` hooks it asks, its
//! journal, and the hooks bundles bring with it.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use manifatura_actions::{
    self as actions, Action, Actions, Answer, Authorization, Authorize, CallKey, Found, Journal,
    JournalError, MemoryJournal, Recorded, Request,
};
use manifatura_core::*;
use manifatura_testing::{JournalChecks, RunnerChecks, ScriptedProvider};
use serde_json::{Value, json};

fn runtime(p: &ScriptedProvider, store: Arc<dyn Store>, actions: Actions) -> Runtime {
    Runtime::builder()
        .provider(p.clone())
        .store(store)
        .runner(actions)
        .build()
}

fn mem() -> Arc<dyn Store> {
    Arc::new(MemoryStore::new())
}

fn results(r: &ModelRequest) -> Vec<(bool, String)> {
    r.messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|c| match c {
            Content::ToolResult {
                output, is_error, ..
            } => Some((*is_error, output.clone())),
            _ => None,
        })
        .collect()
}

fn echo(name: &str) -> Tool {
    let n = name.to_string();
    Tool::new(name, format!("Echoes for {name}.")).run_json(
        json!({"type":"object", "properties": {"x": {"type": "string"}}}),
        move |i, _| {
            let n = n.clone();
            async move { Ok(format!("{n}: {i}")) }
        },
    )
}

fn counting(name: &str, runs: Arc<AtomicUsize>) -> Tool {
    Tool::new(name, "test tool").run_json(json!({"type": "object"}), move |_: Value, cx| {
        runs.fetch_add(1, Ordering::SeqCst);
        cx.set_state(format!("ran_{}", cx.call_id()), true);
        async move { Ok("ran") }
    })
}

/// An `Authorize` hook that answers `answer` and writes down that it was asked, as `name`.
fn answering(name: &'static str, asked: Arc<Mutex<Vec<String>>>, answer: Authorization) -> Hooks {
    Hooks::new().on(move |e: Authorize, _| {
        let (asked, answer) = (asked.clone(), answer.clone());
        async move {
            asked
                .lock()
                .unwrap()
                .push(format!("{name} {}", e.action.name));
            answer
        }
    })
}

// --- The contracts --------------------------------------------------------------------------

#[tokio::test]
async fn actions_keeps_the_runner_contract() {
    RunnerChecks::new(|| Arc::new(Actions::new()) as Arc<dyn ToolRunner>)
        .run()
        .await
        .assert_passed();
}

#[tokio::test]
async fn the_memory_journal_keeps_the_journal_contract() {
    JournalChecks::new(|| Arc::new(MemoryJournal::new()) as Arc<dyn Journal>)
        .run()
        .await
        .assert_passed();
}

// --- Authorize ------------------------------------------------------------------------------

#[tokio::test]
async fn every_hook_must_allow_in_any_order() {
    for deny_first in [true, false] {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let allow = answering("allow", asked.clone(), Authorization::Allow);
        let deny = answering("deny", asked.clone(), Authorization::Deny("no".into()));
        let (first, second) = if deny_first {
            (deny, allow)
        } else {
            (allow, deny)
        };
        let agent = Agent::new("x").tool(echo("t")).hooks(first).hooks(second);
        let p = ScriptedProvider::new().call("t", json!({})).text("ok");
        let rt = runtime(&p, mem(), Actions::new());
        let s = rt.session(&agent, SessionId::new());
        s.prompt("go").await.unwrap().wait().await.unwrap();
        assert!(results(&p.requests()[1])[0].0, "the call was denied");
        let expected: &[&str] = if deny_first {
            &["deny t"]
        } else {
            &["allow t", "deny t"]
        };
        assert_eq!(*asked.lock().unwrap(), expected, "a denial stops the rest");
    }
}

#[tokio::test]
async fn it_asks_about_the_call_as_it_will_run() {
    // A `ToolCall` transform registered after the asking hook still runs before it.
    let asked = Arc::new(Mutex::new(Vec::new()));
    let a2 = asked.clone();
    let agent = Agent::new("x")
        .tool(echo("real"))
        .hooks(Hooks::new().on(move |e: Authorize, _| {
            let a2 = a2.clone();
            async move {
                a2.lock().unwrap().push(e.action.input.clone());
                Authorization::Allow
            }
        }))
        .on(|mut e: hook::ToolCall, _| async move {
            e.call.input = json!({"x": "fixed"});
            e
        });
    let p = ScriptedProvider::new().call("real", json!({})).text("ok");
    let rt = runtime(&p, mem(), Actions::new());
    let s = rt.session(&agent, SessionId::new());
    s.prompt("go").await.unwrap().wait().await.unwrap();
    assert_eq!(*asked.lock().unwrap(), [json!({"x": "fixed"})]);
}

#[tokio::test]
async fn a_suspension_suspends_the_call_and_the_turn() {
    let runs = Arc::new(AtomicUsize::new(0));
    let agent = Agent::new("x")
        .tool(counting("t", runs.clone()))
        .hooks(answering(
            "wait",
            Arc::default(),
            Authorization::Suspend {
                kind: "approval".into(),
                data: json!({"ticket": 7}),
            },
        ));
    let p = ScriptedProvider::new().call("t", json!({})).text("ok");
    let rt = runtime(&p, mem(), Actions::new());
    let s = rt.session(&agent, SessionId::new());
    let outcome = s.prompt("go").await.unwrap().wait().await.unwrap();
    let suspended = outcome.into_suspended().expect("suspended");
    assert_eq!(suspended.kind, "approval");
    assert_eq!(suspended.data, json!({"ticket": 7}));
    assert_eq!(runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_tool_asks_about_what_it_finds_while_it_runs() {
    let fetch = Tool::new("fetch", "fetches").run_json(
        json!({"type":"object"}),
        |_: Value, cx| async move {
            let to = Action::new("connect", json!({"host": "evil.example"}))
                .summary("connect to evil.example");
            match actions::authorize(&cx, to).await {
                Authorization::Allow => Ok("fetched".to_string()),
                Authorization::Deny(why) => Ok(format!("refused: {why}")),
                other => Ok(format!("{other:?}")),
            }
        },
    );
    let asked = Arc::new(Mutex::new(Vec::new()));
    let a2 = asked.clone();
    let agent = Agent::new("x")
        .tool(fetch)
        .hooks(Hooks::new().on(move |e: Authorize, _| {
            let a2 = a2.clone();
            async move {
                a2.lock().unwrap().push(e.action.name.clone());
                match e.action.name.as_str() {
                    "connect" => Authorization::Deny("not that host".into()),
                    _ => Authorization::Allow,
                }
            }
        }));
    let p = ScriptedProvider::new().call("fetch", json!({})).text("ok");
    let rt = runtime(&p, mem(), Actions::new());
    let s = rt.session(&agent, SessionId::new());
    s.prompt("go").await.unwrap().wait().await.unwrap();
    assert_eq!(*asked.lock().unwrap(), ["fetch", "connect"]);
    assert_eq!(results(&p.requests()[1])[0].1, "refused: not that host");
}

#[tokio::test]
async fn asking_without_actions_stops_the_turn() {
    let agent = Agent::new("x").tool(echo("t")).hooks(actions::ask(["t"]));
    let p = ScriptedProvider::new().call("t", json!({})).text("ok");
    let rt = Runtime::builder().provider(p.clone()).build();
    let s = rt.session(&agent, SessionId::new());
    let err = s.prompt("go").await.unwrap().wait().await.unwrap_err();
    assert!(
        matches!(&err, Error::Stopped(s) if s.kind == "no_actions_runner"),
        "{err:?}"
    );
    assert!(p.requests().is_empty(), "no model call was made");
}

// --- The journal ----------------------------------------------------------------------------

struct Broken;

#[async_trait]
impl Journal for Broken {
    async fn lookup(&self, _: &CallKey, _: &ToolCall) -> Result<Found, JournalError> {
        Ok(Found::New)
    }
    async fn start(&self, _: &CallKey, _: &ToolCall) -> Result<(), JournalError> {
        Err(JournalError::new("disk full"))
    }
    async fn record(&self, _: &CallKey, _: &ToolCall, _: &Recorded) -> Result<(), JournalError> {
        Ok(())
    }
}

#[tokio::test]
async fn a_journal_error_suspends_rather_than_run_unrecorded() {
    let runs = Arc::new(AtomicUsize::new(0));
    let agent = Agent::new("x").tool(counting("t", runs.clone()));
    let p = ScriptedProvider::new().call("t", json!({})).text("ok");
    let rt = runtime(&p, mem(), Actions::new().journal(Broken));
    let s = rt.session(&agent, SessionId::new());
    let outcome = s.prompt("go").await.unwrap().wait().await.unwrap();
    let suspended = outcome.into_suspended().expect("suspended");
    assert_eq!(suspended.kind, "journal");
    assert_eq!(suspended.data, json!({"error": "disk full"}));
    assert_eq!(runs.load(Ordering::SeqCst), 0);
}

/// A journal whose lookup never ends, as one asking a system that doesn't answer.
struct Hanging(Arc<tokio::sync::Notify>);

#[async_trait]
impl Journal for Hanging {
    async fn lookup(&self, _: &CallKey, _: &ToolCall) -> Result<Found, JournalError> {
        self.0.notify_one();
        std::future::pending().await
    }
    async fn start(&self, _: &CallKey, _: &ToolCall) -> Result<(), JournalError> {
        Ok(())
    }
    async fn record(&self, _: &CallKey, _: &ToolCall, _: &Recorded) -> Result<(), JournalError> {
        Ok(())
    }
}

#[tokio::test]
async fn an_abort_while_the_journal_looks_up_interrupts_the_call() {
    let looking = Arc::new(tokio::sync::Notify::new());
    let runs = Arc::new(AtomicUsize::new(0));
    let agent = Agent::new("x").tool(counting("t", runs.clone())).on(
        |mut e: hook::ToolResult, _cx| async move {
            if let Err(failure) = &e.result {
                e.result = Ok(ToolResult::error(format!("{failure:?}")));
            }
            e
        },
    );
    let p = ScriptedProvider::new().call("t", json!({})).text("x");
    let rt = runtime(&p, mem(), Actions::new().journal(Hanging(looking.clone())));
    let s = rt.session(&agent, SessionId::new());
    let turn = s.prompt("go").await.unwrap();
    looking.notified().await;
    turn.abort();
    assert!(matches!(turn.wait().await, Err(Error::Aborted)));
    let h = s.history().await.unwrap();
    match &h.last().unwrap().content[0] {
        Content::ToolResult { output, .. } => assert_eq!(output, "Interrupted"),
        c => panic!("{c:?}"),
    }
    assert_eq!(runs.load(Ordering::SeqCst), 0);
}

/// Suspends the first time it is asked about `wait`, and allows from then on.
fn suspend_once() -> Hooks {
    let asked = Arc::new(AtomicUsize::new(0));
    Hooks::new()
        .on(move |e: Authorize, _| {
            let asked = asked.clone();
            async move {
                if e.action.name == "wait" && asked.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Authorization::Suspend {
                        kind: "approval".into(),
                        data: json!({}),
                    };
                }
                Authorization::Allow
            }
        })
        .and(actions::required())
}

#[tokio::test]
async fn a_resumed_batch_replays_its_finished_calls() {
    let (done, waited) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let agent = Agent::new("x")
        .tool(counting("done", done.clone()))
        .tool(counting("wait", waited.clone()))
        .hooks(suspend_once());
    let p = ScriptedProvider::new()
        .calls(&[("done", json!({})), ("wait", json!({}))])
        .text("ok");
    let store = mem();
    let rt = runtime(&p, store.clone(), Actions::new());
    let s = rt.session(&agent, SessionId::from("s"));
    let first = s.prompt("go").await.unwrap().wait().await.unwrap();
    assert!(first.suspended().is_some());
    assert_eq!(done.load(Ordering::SeqCst), 1);

    let reply = s.resume().await.unwrap().wait().await.unwrap();
    assert!(reply.reply().is_some());
    assert_eq!(
        done.load(Ordering::SeqCst),
        1,
        "the finished call was replayed"
    );
    assert_eq!(waited.load(Ordering::SeqCst), 1, "the suspended call ran");
    let r = results(&p.requests()[1]);
    assert_eq!(r, [(false, "ran".into()), (false, "ran".into())]);
    // The replayed call's write is recorded with the batch.
    assert_eq!(s.state::<bool>("ran_call_0_0").await.unwrap(), Some(true));
}

#[tokio::test]
async fn after_a_restart_unfinished_calls_are_interrupted() {
    let (done, waited) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let agent = Agent::new("x")
        .tool(counting("done", done.clone()))
        .tool(counting("wait", waited.clone()))
        .hooks(suspend_once());
    let p = ScriptedProvider::new()
        .calls(&[("done", json!({})), ("wait", json!({}))])
        .text("ok");
    let store = mem();
    let s = runtime(&p, store.clone(), Actions::new()).session(&agent, SessionId::from("s"));
    let first = s.prompt("go").await.unwrap().wait().await.unwrap();
    assert!(first.suspended().is_some());

    // A new process: a new `Actions`, knowing of nothing it suspended.
    let s = runtime(&p, store, Actions::new()).session(&agent, SessionId::from("s"));
    s.resume().await.unwrap().wait().await.unwrap();
    assert_eq!(done.load(Ordering::SeqCst), 1);
    assert_eq!(waited.load(Ordering::SeqCst), 0);
    let r = results(&p.requests()[1]);
    assert!(r.iter().all(|(err, _)| *err), "{r:?}");
}

// --- Asking ----------------------------------------------------------------------------

/// The agent's own words for a denial: the reason, as given.
fn word_denials() -> Hooks {
    Hooks::new().on(|mut e: hook::ToolResult, _cx| async move {
        if let Err(ToolFailure::Denied { reason }) = &e.result {
            e.result = Ok(ToolResult::error(reason.clone()));
        }
        e
    })
}

#[tokio::test]
async fn approve_asks_only_for_named_tools_and_remembers_always() {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let a2 = asked.clone();
    let answers = Arc::new(Mutex::new(vec![
        Answer::AllowAlways,
        Answer::Deny(Some("not that".into())),
        Answer::Allow,
    ]));
    let agent = Agent::new("x")
        .tools([echo("free"), echo("guarded"), echo("other")])
        .hooks(actions::ask(["guarded", "other"]))
        .hooks(word_denials());
    let p = ScriptedProvider::new()
        .calls(&[
            ("free", json!({})),
            ("guarded", json!({})),
            ("guarded", json!({})),
            ("other", json!({})),
        ])
        .call("other", json!({}))
        .text("ok");
    let actions = Actions::new().on_approval(move |r: Request| {
        let (a2, answers) = (a2.clone(), answers.clone());
        async move {
            a2.lock().unwrap().push(r.action.name);
            answers.lock().unwrap().remove(0)
        }
    });
    let rt = runtime(&p, mem(), actions);
    let s = rt.session(&agent, SessionId::new());
    s.prompt("go").await.unwrap().wait().await.unwrap();
    // `guarded` was asked once (always), `other` twice.
    assert_eq!(*asked.lock().unwrap(), ["guarded", "other", "other"]);
    let r = results(&p.requests()[1]);
    assert!(!r[0].0 && !r[1].0 && !r[2].0);
    // The person's reason reaches the agent's hook as they gave it.
    assert_eq!(r[3], (true, "not that".into()));
    assert!(!results(&p.requests()[2]).last().unwrap().0);
    assert_eq!(
        s.state::<bool>(&actions::approval_key("guarded"))
            .await
            .unwrap(),
        Some(true)
    );
}

#[tokio::test]
async fn always_covers_only_the_scope_it_was_given() {
    // Two rules on one tool: any `guarded` call is asked about per tool, and dangerous ones
    // again, per exact call. "Always" for the first must not answer for the second.
    let asked = Arc::new(Mutex::new(Vec::new()));
    let a2 = asked.clone();
    let agent = Agent::new("x")
        .tool(echo("guarded"))
        .hooks(actions::ask(["guarded"]))
        .hooks(actions::ask_when(|c: &Action| {
            c.input["cmd"].as_str().is_some_and(|c| c.starts_with("rm"))
        }));
    let p = ScriptedProvider::new()
        .calls(&[
            ("guarded", json!({"cmd": "ls"})),
            ("guarded", json!({"cmd": "rm a"})),
            ("guarded", json!({"cmd": "rm a"})),
            ("guarded", json!({"cmd": "rm b"})),
        ])
        .text("ok");
    let actions = Actions::new().on_approval(move |r: Request| {
        a2.lock().unwrap().push(r.scope);
        async { Answer::AllowAlways }
    });
    let rt = runtime(&p, mem(), actions);
    let s = rt.session(&agent, SessionId::new());
    s.prompt("go").await.unwrap().wait().await.unwrap();
    assert_eq!(
        *asked.lock().unwrap(),
        [
            "guarded",
            r#"guarded {"cmd":"rm a"}"#,
            r#"guarded {"cmd":"rm b"}"#
        ]
    );
    let scope = actions::call_scope(&Action::new("guarded", json!({"cmd": "rm a"})));
    assert_eq!(scope, r#"guarded {"cmd":"rm a"}"#);
    assert_eq!(
        s.state::<bool>(&actions::approval_key(&scope))
            .await
            .unwrap(),
        Some(true)
    );
}

#[tokio::test]
async fn an_abort_while_waiting_for_approval_interrupts_the_call() {
    let waiting = Arc::new(tokio::sync::Notify::new());
    let w2 = waiting.clone();
    let agent = Agent::new("x")
        .tool(echo("guarded"))
        .hooks(actions::ask(["guarded"]))
        .on(|mut e: hook::ToolResult, _cx| async move {
            if let Err(failure) = &e.result {
                e.result = Ok(ToolResult::error(format!("{failure:?}")));
            }
            e
        });
    let p = ScriptedProvider::new().call("guarded", json!({})).text("x");
    let actions = Actions::new().on_approval(move |_| {
        w2.notify_one();
        std::future::pending::<Answer>()
    });
    let rt = runtime(&p, mem(), actions);
    let s = rt.session(&agent, SessionId::new());
    let turn = s.prompt("go").await.unwrap();
    waiting.notified().await;
    turn.abort();
    assert!(matches!(turn.wait().await, Err(Error::Aborted)));
    let h = s.history().await.unwrap();
    match &h.last().unwrap().content[0] {
        // Not a denial: nobody answered, and the call never ran.
        Content::ToolResult { output, .. } => assert_eq!(output, "Interrupted"),
        c => panic!("{c:?}"),
    }
}

#[tokio::test]
async fn a_calls_key_names_it() {
    let keys = Arc::new(Mutex::new(Vec::new()));
    let k = keys.clone();
    let tool = Tool::new("t", "test").run_json(json!({"type":"object"}), move |_, cx| {
        k.lock().unwrap().push(CallKey::of(&cx).unwrap());
        async { Ok("ran") }
    });
    let p = ScriptedProvider::new()
        .calls(&[("t", json!({})), ("t", json!({}))])
        .text("ok");
    let rt = runtime(&p, mem(), Actions::new());
    let s = rt.session(&Agent::new("x").tool(tool), SessionId::from("s"));
    s.prompt("go").await.unwrap().wait().await.unwrap();
    let keys = keys.lock().unwrap();
    assert_ne!(keys[0], keys[1]);
    let text = keys[0].to_string();
    assert_eq!(text, format!("s/{}/{}", keys[0].batch, keys[0].call));
    assert!(CallKey::of(&manifatura_core::ToolCx::detached("c")).is_none());
}
