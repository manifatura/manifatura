//! How resolved tool calls run: the session's `ToolRunner`, how sessions get one, and calls
//! that end `ToolFailure::Suspended`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use manifatura_core::*;
use manifatura_testing::{MemoryEnv, ScriptedProvider};
use serde_json::{Value, json};

fn mem() -> Arc<dyn Store> {
    Arc::new(MemoryStore::new())
}

fn runtime(p: &ScriptedProvider, store: Arc<dyn Store>) -> RuntimeBuilder {
    Runtime::builder()
        .provider(p.clone())
        .store(store)
        .model("m")
}

fn counting(name: &str, runs: Arc<AtomicUsize>, out: &'static str) -> Tool {
    Tool::new(name, "test tool").run_json(json!({"type": "object"}), move |_: Value, cx| {
        runs.fetch_add(1, Ordering::SeqCst);
        cx.set_state(format!("ran_{}", cx.call_id()), true);
        async move { Ok(out) }
    })
}

fn sequential(name: &str, runs: Arc<AtomicUsize>, out: &'static str) -> Tool {
    Tool::new(name, "test tool").sequential().run_json(
        json!({"type": "object"}),
        move |_: Value, _| {
            runs.fetch_add(1, Ordering::SeqCst);
            async move { Ok(out) }
        },
    )
}

/// What a runner saw of each call: its name, input and batch.
#[derive(Clone, Debug, PartialEq)]
struct Seen {
    name: String,
    input: Value,
    message_entry: Option<String>,
}

/// A runner that writes down each call, then invokes the tool, answers in its place, or
/// suspends, as `decide` says for the call's name.
#[derive(Clone)]
struct Recording {
    seen: Arc<Mutex<Vec<Seen>>>,
    decide: fn(&str) -> Decide,
}

#[derive(Clone, Copy)]
enum Decide {
    Invoke,
    Answer,
    Suspend,
}

impl Recording {
    fn new(decide: fn(&str) -> Decide) -> Self {
        Self {
            seen: Arc::default(),
            decide,
        }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait]
impl ToolRunner for Recording {
    async fn run(&self, call: &ToolCall, tool: &Tool, cx: ToolCx) -> ToolOutcome {
        self.seen.lock().unwrap().push(Seen {
            name: call.name.clone(),
            input: call.input.clone(),
            message_entry: cx.message_entry().map(str::to_string),
        });
        match (self.decide)(&call.name) {
            Decide::Invoke => tool.call(call.input.clone(), cx).await,
            Decide::Answer => Ok(ToolResult::ok("from the runner")),
            Decide::Suspend => Err(ToolFailure::Suspended {
                kind: "approval".into(),
                data: json!({ "call": cx.call_id() }),
            }),
        }
    }
}

fn invoke(_: &str) -> Decide {
    Decide::Invoke
}

fn tool_messages(entries: &[Entry]) -> usize {
    entries
        .iter()
        .filter(|e| matches!(&e.record, Record::Message { message } if message.role == Role::Tool))
        .count()
}

#[tokio::test]
async fn the_runner_sees_the_call_as_the_tool_call_hooks_left_it() {
    let runs = Arc::new(AtomicUsize::new(0));
    let runner = Recording::new(invoke);
    let p = ScriptedProvider::new()
        .call("alias", json!({"x": 1}))
        .text("done");
    let agent = Agent::new("x")
        .tool(counting("echo", runs.clone(), "echoed"))
        .on(|mut e: hook::ToolCall, _| async move {
            if e.call.name == "alias" {
                e.call.name = "echo".into();
                e.call.input = json!({"x": 2});
            }
            hook::ToolDecision::Run(e)
        });
    let rt = runtime(&p, mem()).runner(runner.clone()).build();
    let s = rt.session(&agent, SessionId::from("s"));
    s.prompt("go").await.unwrap().wait().await.unwrap();

    assert_eq!(runs.load(Ordering::SeqCst), 1);
    let seen = runner.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        (seen[0].name.as_str(), &seen[0].input),
        ("echo", &json!({"x": 2}))
    );
}

#[tokio::test]
async fn a_runner_may_answer_without_invoking_the_tool() {
    let runs = Arc::new(AtomicUsize::new(0));
    let p = ScriptedProvider::new().call("echo", json!({})).text("done");
    let agent = Agent::new("x").tool(counting("echo", runs.clone(), "echoed"));
    let rt = runtime(&p, mem())
        .runner(Recording::new(|_| Decide::Answer))
        .build();
    let s = rt.session(&agent, SessionId::from("s"));
    s.prompt("go").await.unwrap().wait().await.unwrap();

    assert_eq!(runs.load(Ordering::SeqCst), 0);
    let last = p.requests().last().cloned().unwrap();
    assert!(
        last.messages
            .iter()
            .any(|m| m.content.iter().any(|c| matches!(
                c,
                Content::ToolResult { output, .. } if output == "from the runner"
            )))
    );
}

#[tokio::test]
async fn unknown_tools_and_invalid_input_never_reach_the_runner() {
    let runs = Arc::new(AtomicUsize::new(0));
    let runner = Recording::new(invoke);
    let p = ScriptedProvider::new()
        .calls(&[("missing", json!({})), ("echo", json!("not an object"))])
        .text("done");
    let agent = Agent::new("x").tool(counting("echo", runs.clone(), "echoed"));
    let rt = runtime(&p, mem()).runner(runner.clone()).build();
    let s = rt.session(&agent, SessionId::from("s"));
    s.prompt("go").await.unwrap().wait().await.unwrap();

    assert!(runner.seen().is_empty());
    assert_eq!(runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_agents_runner_wins_over_the_runtimes() {
    let p = ScriptedProvider::new().call("echo", json!({})).text("done");
    let (outer, own) = (Recording::new(invoke), Recording::new(invoke));
    let agent = Agent::new("x")
        .tool(counting("echo", Arc::default(), "echoed"))
        .runner(own.clone());
    let rt = runtime(&p, mem()).runner(outer.clone()).build();
    let s = rt.session(&agent, SessionId::from("s"));
    s.prompt("go").await.unwrap().wait().await.unwrap();

    assert!(outer.seen().is_empty());
    assert_eq!(own.seen().len(), 1);
}

#[tokio::test]
async fn tools_and_hooks_find_the_sessions_runner_by_its_type() {
    let found = Arc::new(Mutex::new(Vec::new()));
    let (in_tool, in_hook) = (found.clone(), found.clone());
    let p = ScriptedProvider::new().call("look", json!({})).text("done");
    let look =
        Tool::new("look", "test tool").run_json(json!({"type": "object"}), move |_: Value, cx| {
            in_tool.lock().unwrap().push(format!(
                "tool {} {}",
                cx.runner::<Recording>().is_some(),
                cx.runner::<Plain>().is_some()
            ));
            async { Ok("looked") }
        });
    let agent = Agent::new("x")
        .tool(look)
        .on(move |_: hook::TurnStart, cx| {
            in_hook
                .lock()
                .unwrap()
                .push(format!("hook {}", cx.runner::<Recording>().is_some()));
            async {}
        });
    let rt = runtime(&p, mem()).runner(Recording::new(invoke)).build();
    let s = rt.session(&agent, SessionId::from("s"));
    s.prompt("go").await.unwrap().wait().await.unwrap();

    assert_eq!(*found.lock().unwrap(), ["hook true", "tool true false"]);
}

/// Passes every call to its tool.
struct Plain;

#[async_trait]
impl ToolRunner for Plain {
    async fn run(&self, call: &ToolCall, tool: &Tool, cx: ToolCx) -> ToolOutcome {
        tool.call(call.input.clone(), cx).await
    }
}

#[tokio::test]
async fn a_child_session_runs_with_its_parents_env_and_runner() {
    // The parent calls `spawn`, whose tool prompts a child; the child calls `where`.
    let p = ScriptedProvider::new()
        .call("spawn", json!({}))
        .call("where", json!({}))
        .text("child done")
        .text("parent done");
    let runner = Recording::new(invoke);
    let place =
        Tool::new("where", "test tool").run_json(json!({"type": "object"}), |_: Value, cx| {
            let cwd = cx.env().cwd().display().to_string();
            async move { Ok(cwd) }
        });
    let child_agent = Agent::new("child").name("child").tool(place);
    let spawn =
        Tool::new("spawn", "test tool").run_json(json!({"type": "object"}), move |_: Value, cx| {
            let child_agent = child_agent.clone();
            async move {
                let child = cx.child(&child_agent, SessionId::from("child"));
                let reply = child.prompt("look").await?.wait().await?;
                Ok(reply.into_reply().map(|r| r.text).unwrap_or_default())
            }
        });
    let parent = Agent::new("parent")
        .tool(spawn)
        .env(MemoryEnv::new("/tenant"))
        .runner(runner.clone());
    let store = mem();
    // The runtime has neither, so what the child gets can only come from its parent.
    let rt = runtime(&p, store.clone()).build();
    let s = rt.session(&parent, SessionId::from("parent"));
    s.prompt("go").await.unwrap().wait().await.unwrap();

    let names: Vec<String> = runner.seen().into_iter().map(|s| s.name).collect();
    assert_eq!(names, ["spawn", "where"]);
    let child = store.load(&SessionId::from("child")).await.unwrap();
    assert!(child.iter().any(|e| matches!(
        &e.record,
        Record::Message { message } if message.content.iter().any(|c| matches!(
            c,
            Content::ToolResult { output, .. } if output == "/tenant"
        ))
    )));
}

#[tokio::test]
async fn a_childs_own_env_and_runner_win_over_its_parents() {
    let p = ScriptedProvider::new()
        .call("spawn", json!({}))
        .call("where", json!({}))
        .text("child done")
        .text("parent done");
    let (parents, own) = (Recording::new(invoke), Recording::new(invoke));
    let place =
        Tool::new("where", "test tool").run_json(json!({"type": "object"}), |_: Value, cx| {
            let cwd = cx.env().cwd().display().to_string();
            async move { Ok(cwd) }
        });
    let child_agent = Agent::new("child")
        .tool(place)
        .env(MemoryEnv::new("/own"))
        .runner(own.clone());
    let spawn =
        Tool::new("spawn", "test tool").run_json(json!({"type": "object"}), move |_: Value, cx| {
            let child_agent = child_agent.clone();
            async move {
                let child = cx.child(&child_agent, SessionId::from("child"));
                child.prompt("look").await?.wait().await?;
                Ok("spawned")
            }
        });
    let parent = Agent::new("parent")
        .tool(spawn)
        .env(MemoryEnv::new("/tenant"))
        .runner(parents.clone());
    let store = mem();
    let rt = runtime(&p, store.clone()).build();
    rt.session(&parent, SessionId::from("parent"))
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();

    assert_eq!(parents.seen().len(), 1);
    assert_eq!(own.seen().len(), 1);
    let child = store.load(&SessionId::from("child")).await.unwrap();
    assert!(child.iter().any(|e| matches!(
        &e.record,
        Record::Message { message } if message.content.iter().any(|c| matches!(
            c,
            Content::ToolResult { output, .. } if output == "/own"
        ))
    )));
}

#[tokio::test]
async fn a_suspended_call_lets_its_siblings_finish_and_records_nothing() {
    let (a, c) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let p = ScriptedProvider::new().calls(&[("a", json!({})), ("b", json!({})), ("c", json!({}))]);
    let store = mem();
    let agent = Agent::new("x")
        .tool(counting("a", a.clone(), "ra"))
        .tool(counting("b", Arc::default(), "rb"))
        .tool(counting("c", c.clone(), "rc"))
        .on(|e: hook::ToolResult, _| async move {
            assert_ne!(e.call.name, "b", "no result hook runs for a suspended call");
            e
        });
    let rt = runtime(&p, store.clone())
        .runner(Recording::new(|name| match name {
            "b" => Decide::Suspend,
            _ => Decide::Invoke,
        }))
        .build();
    let s = rt.session(&agent, SessionId::from("s"));
    let suspended = s
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_suspended()
        .expect("suspended");

    assert_eq!(suspended.kind, "approval");
    assert_eq!(suspended.data, json!({ "call": "call_0_1" }));
    assert_eq!([a.load(Ordering::SeqCst), c.load(Ordering::SeqCst)], [1, 1]);
    let entries = store.load(&SessionId::from("s")).await.unwrap();
    assert_eq!(tool_messages(&entries), 0);
    assert!(
        !entries
            .iter()
            .any(|e| matches!(&e.record, Record::State { .. }))
    );
}

#[tokio::test]
async fn no_call_starts_after_a_suspended_sequential_one() {
    let (first, second) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let p = ScriptedProvider::new().calls(&[("first", json!({})), ("second", json!({}))]);
    let runner = Recording::new(|name| match name {
        "first" => Decide::Suspend,
        _ => Decide::Invoke,
    });
    let agent = Agent::new("x")
        .tool(sequential("first", first.clone(), "r1"))
        .tool(sequential("second", second.clone(), "r2"));
    let rt = runtime(&p, mem()).runner(runner.clone()).build();
    let s = rt.session(&agent, SessionId::from("s"));
    let outcome = s.prompt("go").await.unwrap().wait().await.unwrap();

    assert!(outcome.suspended().is_some());
    assert_eq!(
        runner.seen().len(),
        1,
        "only the first call reached the runner"
    );
    assert_eq!(
        [first.load(Ordering::SeqCst), second.load(Ordering::SeqCst)],
        [0, 0]
    );
}

#[tokio::test]
async fn message_entry_names_the_assistant_message_of_each_batch() {
    let p = ScriptedProvider::new()
        .call("echo", json!({}))
        .call("echo", json!({}))
        .text("done");
    let runner = Recording::new(invoke);
    let store = mem();
    let agent = Agent::new("x").tool(counting("echo", Arc::default(), "echoed"));
    let rt = runtime(&p, store.clone()).runner(runner.clone()).build();
    let s = rt.session(&agent, SessionId::from("s"));
    s.prompt("go").await.unwrap().wait().await.unwrap();

    let entries = store.load(&SessionId::from("s")).await.unwrap();
    let calling: Vec<Option<String>> = entries
        .iter()
        .filter(|e| matches!(
            &e.record,
            Record::Message { message } if message.role == Role::Assistant && !message.tool_calls().is_empty()
        ))
        .map(|e| Some(e.id.clone()))
        .collect();
    let seen: Vec<Option<String>> = runner.seen().into_iter().map(|s| s.message_entry).collect();
    assert_eq!(calling.len(), 2);
    assert_eq!(seen, calling);
    assert_ne!(seen[0], seen[1]);
}

#[tokio::test]
async fn a_runner_reads_what_the_call_wrote() {
    let tool =
        Tool::new("writes", "test tool").run_json(json!({"type": "object"}), |_: Value, cx| {
            cx.set_state("k", 1);
            cx.custom("audit", json!({"n": 1}));
            async { Ok("wrote") }
        });
    let cx = ToolCx::detached("c");
    tool.call(json!({}), cx.clone()).await.unwrap();
    assert_eq!(cx.state_writes(), [("k".to_string(), json!(1))]);
    assert_eq!(
        cx.custom_records(),
        [("audit".to_string(), json!({"n": 1}))]
    );
}
