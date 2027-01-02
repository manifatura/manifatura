use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use manifatura_core::*;
use manifatura_testing::{FailingStore, ScriptedProvider, reply};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

fn runtime(p: &ScriptedProvider, store: Arc<dyn Store>) -> Runtime {
    Runtime::builder().provider(p.clone()).store(store).build()
}

fn mem() -> Arc<dyn Store> {
    Arc::new(MemoryStore::new())
}

fn kinds(entries: &[Entry]) -> Vec<&'static str> {
    entries
        .iter()
        .map(|e| match &e.record {
            Record::Header { .. } => "header",
            Record::Message { message } => match message.role {
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::Tool => "tool",
                Role::System => "note",
            },
            Record::State { .. } => "state",
            Record::Compaction { .. } => "compaction",
            Record::Custom { .. } => "custom",
            Record::Label { .. } => "label",
            Record::ModelChange { .. } => "model",
            Record::Branch { .. } => "branch",
            Record::ModelCall { .. } => "call",
            _ => "other",
        })
        .collect()
}

fn texts(messages: &[Message]) -> Vec<String> {
    messages.iter().map(Message::text).collect()
}

fn last_result(r: &ModelRequest) -> (bool, String) {
    match &r.messages.last().unwrap().content[0] {
        Content::ToolResult {
            output, is_error, ..
        } => (*is_error, output.clone()),
        c => panic!("{c:?}"),
    }
}

#[derive(Deserialize, JsonSchema)]
struct Lookup {
    order_id: String,
}

fn lookup() -> Tool {
    Tool::new("lookup_order", "Look up an order.").run(|i: Lookup, cx: ToolCx| async move {
        cx.set_state("last_order", &i.order_id);
        Ok(Json(json!({ "id": i.order_id, "status": "shipped" })))
    })
}

fn echo(name: &str) -> Tool {
    let n = name.to_string();
    Tool::new(name, "Echoes.").run_json(json!({"type":"object"}), move |i, _| {
        let n = n.clone();
        async move { Ok(format!("{n}: {i}")) }
    })
}

/// A compactor that records the plans it sees and answers with a fixed summary.
#[derive(Default)]
struct Fixed {
    summary: String,
    plans: Mutex<Vec<CompactPlan>>,
}

impl Fixed {
    fn new(summary: &str) -> Arc<Self> {
        Arc::new(Self {
            summary: summary.into(),
            plans: Mutex::default(),
        })
    }
}

#[async_trait]
impl Compactor for Fixed {
    // Keeps only the last message: these tests count no tokens.
    fn keep_recent_tokens(&self, _context: u64) -> u64 {
        0
    }
    async fn summarize(
        &self,
        plan: &CompactPlan,
        _cx: &CompactCx,
    ) -> Result<String, CompactionError> {
        self.plans.lock().unwrap().push(plan.clone());
        Ok(self.summary.clone())
    }
}

// --- The loop -----------------------------------------------------------------------------

#[tokio::test]
async fn text_reply_writes_only_tree_records() {
    let p = ScriptedProvider::new().text("hello");
    let store = mem();
    let rt = runtime(&p, store.clone());
    let s = rt.session(&Agent::new("Be brief."), SessionId::from("s1"));
    let reply = s
        .prompt("hi")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(reply.text, "hello");

    let entries = store.load(&SessionId::from("s1")).await.unwrap();
    assert_eq!(kinds(&entries), ["header", "user", "assistant", "call"]);
    let req = &p.requests()[0];
    assert_eq!(req.system, "Be brief.");
    assert_eq!(req.model, "scripted");
}

#[tokio::test]
async fn typed_tool_round_trip_and_state() {
    let p = ScriptedProvider::new()
        .call("lookup_order", json!({ "order_id": "42" }))
        .text("Order 42 has shipped.");
    let rt = runtime(&p, mem());
    let s = rt.session(&Agent::new("Support.").tool(lookup()), SessionId::from("s"));
    let mut turn = s.prompt("where is 42?").await.unwrap();
    let mut names = Vec::new();
    while let Some(e) = turn.next_event().await {
        names.push(
            serde_json::to_value(&e).unwrap()["type"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }
    assert!(names.contains(&"action.started".to_string()));
    assert_eq!(names.last().unwrap(), "turn.completed");
    assert_eq!(
        turn.wait().await.unwrap().into_reply().unwrap().text,
        "Order 42 has shipped."
    );

    assert_eq!(
        p.requests()[0].tools[0].input_schema["required"],
        json!(["order_id"])
    );
    let (err, out) = last_result(&p.requests()[1]);
    assert!(!err && out.contains("shipped"));
    assert_eq!(
        s.state::<String>("last_order").await.unwrap().as_deref(),
        Some("42")
    );
}

#[tokio::test]
async fn invalid_input_unknown_tool_and_non_object_input_are_tool_errors() {
    let p = ScriptedProvider::new()
        .calls(&[
            ("lookup_order", json!({ "wrong": 1 })),
            ("nope", json!({})),
            ("lookup_order", json!("42")),
        ])
        .text("sorry");
    let rt = runtime(&p, mem());
    let (seen, failed) = failures();
    let s = rt.session(
        &Agent::new("x").tool(lookup()).hooks(seen),
        SessionId::new(),
    );
    s.prompt("go").await.unwrap().wait().await.unwrap();
    let errs: Vec<(bool, String)> = p.requests()[1]
        .messages
        .last()
        .unwrap()
        .content
        .iter()
        .map(|c| match c {
            Content::ToolResult {
                output, is_error, ..
            } => (*is_error, output.clone()),
            _ => unreachable!(),
        })
        .collect();
    assert!(errs.iter().all(|e| *e == (true, String::new())), "{errs:?}");
    // Calls answered without running reach the hooks first; the typed tool runs after.
    let failed = failed.lock().unwrap();
    assert_eq!(
        failed[0],
        ToolFailure::Unknown {
            known: vec!["lookup_order".into()]
        }
    );
    // The core does not repair inputs: that is a hook's job.
    assert_eq!(failed[1], ToolFailure::InvalidInput { error: None });
    assert!(
        matches!(&failed[2], ToolFailure::InvalidInput { error: Some(e) } if e.contains("order_id")),
        "{failed:?}"
    );
}

#[tokio::test]
async fn parallel_tools_run_concurrently_sequential_alone() {
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mk = |name: &str| {
        let b = barrier.clone();
        Tool::new(name, "waits for its sibling").run_json(json!({"type":"object"}), move |_, _| {
            let b = b.clone();
            async move {
                // Deadlocks (and times out) unless both calls run at the same time.
                b.wait().await;
                Ok("done")
            }
        })
    };
    let seq = Tool::new("seq", "sequential")
        .sequential()
        .run_json(json!({"type":"object"}), |_, _| async { Ok("seq") });
    let p = ScriptedProvider::new()
        .calls(&[("a", json!({})), ("b", json!({})), ("seq", json!({}))])
        .text("ok");
    let rt = runtime(&p, mem());
    let agent = Agent::new("x").tool(mk("a")).tool(mk("b")).tool(seq);
    let s = rt.session(&agent, SessionId::new());
    let r = tokio::time::timeout(Duration::from_secs(2), async {
        s.prompt("go").await.unwrap().wait().await
    })
    .await
    .expect("parallel tools deadlocked");
    assert_eq!(r.unwrap().into_reply().unwrap().text, "ok");
}

/// A tool that records whether it ran, and a reply that calls it, cut off at the output limit.
fn cut_off_call() -> (Tool, Arc<AtomicBool>, Response) {
    let ran = Arc::new(AtomicBool::new(false));
    let r2 = ran.clone();
    let tool = Tool::new("t", "t").run_json(json!({"type":"object"}), move |_, _| {
        r2.store(true, Ordering::SeqCst);
        async { Ok("ran") }
    });
    let truncated = reply(
        vec![
            Content::text("let me"),
            Content::ToolCall {
                id: "c1".into(),
                name: "t".into(),
                input: json!({}),
            },
        ],
        StopReason::Length,
    );
    (tool, ran, truncated)
}

#[tokio::test]
async fn a_tool_call_cut_off_at_the_output_limit_fails_the_turn_and_runs_nothing() {
    let (tool, ran, mut truncated) = cut_off_call();
    truncated.usage.output = 100;
    let p = ScriptedProvider::new().respond(truncated);
    let rt = runtime(&p, mem());
    let s = rt.session(&Agent::new("x").tool(tool), SessionId::new());
    let r = s.prompt("go").await.unwrap().wait().await;
    assert!(
        matches!(&r, Err(Error::Model(e)) if e.kind == ErrorKind::OutputLimit),
        "{r:?}"
    );
    assert!(!ran.load(Ordering::SeqCst));
    // Nothing of the cut-off reply is recorded, but what the call used is.
    assert_eq!(texts(&s.history().await.unwrap()), ["go"]);
    let entries = s.entries().await.unwrap();
    assert!(
        entries
            .iter()
            .any(|e| matches!(&e.record, Record::ModelCall { call } if call.usage.output == 100))
    );
}

#[tokio::test]
async fn a_hook_retries_a_cut_off_call_with_a_higher_limit() {
    let (tool, ran, truncated) = cut_off_call();
    let p = ScriptedProvider::new()
        .respond(truncated)
        .call("t", json!({}))
        .text("done");
    let agent = Agent::new("x")
        .tool(tool)
        .max_tokens(100)
        .on(|e: hook::ModelError, cx: HookCx| async move {
            if e.error.kind == ErrorKind::OutputLimit {
                cx.set_state("max_tokens", 1000);
                return hook::Recover::Retry;
            }
            hook::Recover::Fail
        })
        .on(|mut e: hook::Request, cx: HookCx| async move {
            if let Some(n) = cx.state::<u32>("max_tokens") {
                e.request.max_tokens = Some(n);
            }
            e
        });
    let rt = runtime(&p, mem());
    let s = rt.session(&agent, SessionId::new());
    let r = s
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(r.text, "done");
    assert!(ran.load(Ordering::SeqCst));
    let reqs = p.requests();
    assert_eq!(reqs[0].max_tokens, Some(100));
    assert_eq!(reqs[1].max_tokens, Some(1000));
    // The retried request is the first one again: the cut-off reply was never recorded.
    assert_eq!(texts(&reqs[1].messages), ["go"]);
}

#[tokio::test]
async fn a_text_reply_cut_off_at_the_output_limit_finishes_the_turn() {
    let p = ScriptedProvider::new()
        .respond(reply(vec![Content::text("a long ans")], StopReason::Length));
    let rt = runtime(&p, mem());
    let s = rt.session(&Agent::new("x"), SessionId::new());
    let r = s
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(r.text, "a long ans");
}

#[tokio::test]
async fn deferred_tools_are_not_offered_but_can_be_called() {
    let p = ScriptedProvider::new().call("hidden", json!({})).text("ok");
    let rt = runtime(&p, mem());
    let agent = Agent::new("x")
        .tool(echo("shown"))
        .tool(echo("hidden").with_deferred(true));
    let s = rt.session(&agent, SessionId::new());
    s.prompt("go").await.unwrap().wait().await.unwrap();
    let reqs = p.requests();
    let offered: Vec<&str> = reqs[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(offered, ["shown"]);
    let (err, out) = last_result(&reqs[1]);
    assert!(!err && out.starts_with("hidden"));
}

#[tokio::test]
async fn reload_restores_history_and_state_and_repairs_dangling_calls() {
    let store = mem();
    let id = SessionId::from("resume");
    {
        let p = ScriptedProvider::new()
            .call("lookup_order", json!({"order_id": "9"}))
            .text("done");
        let rt = runtime(&p, store.clone());
        let s = rt.session(&Agent::new("x").tool(lookup()), id.clone());
        s.prompt("one").await.unwrap().wait().await.unwrap();
    }
    // Simulate a crash after an assistant tool call was recorded, before its results were.
    let entries = store.load(&id).await.unwrap();
    let leaf = entries.last().unwrap().id.clone();
    let user = Entry::new(
        Some(leaf),
        Record::Message {
            message: Message::user("two"),
        },
    );
    let call = Entry::new(
        Some(user.id.clone()),
        Record::Message {
            message: Message::new(
                Role::Assistant,
                vec![Content::ToolCall {
                    id: "c9".into(),
                    name: "lookup_order".into(),
                    input: json!({}),
                }],
            ),
        },
    );
    store.append(&id, &[user, call]).await.unwrap();

    let p = ScriptedProvider::new().text("back");
    let rt = runtime(&p, store.clone());
    let (seen, failed) = failures();
    let s = rt.session(&Agent::new("x").tool(lookup()).hooks(seen), id.clone());
    assert_eq!(
        s.state::<String>("last_order").await.unwrap().as_deref(),
        Some("9")
    );
    s.prompt("three").await.unwrap().wait().await.unwrap();

    let msgs = &p.requests()[0].messages;
    let repaired = &msgs[msgs.len() - 2];
    assert_eq!(repaired.role, Role::Tool);
    assert!(matches!(
        &repaired.content[0],
        Content::ToolResult { call_id, is_error: true, .. } if call_id == "c9"
    ));
    assert_eq!(*failed.lock().unwrap(), [ToolFailure::Interrupted]);
    assert_eq!(msgs.last().unwrap().text(), "three");
    // The result is recorded, not made up each time the session is read.
    let entries = store.load(&id).await.unwrap();
    assert!(
        entries
            .iter()
            .any(|e| matches!(&e.record, Record::Message { message }
        if message.role == Role::Tool))
    );
}

#[tokio::test]
async fn abort_ends_the_turn_and_keeps_what_finished() {
    let slow =
        Tool::new("slow", "slow").run_json(json!({"type":"object"}), |_, cx: ToolCx| async move {
            cx.abort().aborted().await;
            Ok("stopped")
        });
    let p = ScriptedProvider::new()
        .call("slow", json!({}))
        .text("never");
    let store = mem();
    let rt = runtime(&p, store.clone());
    let s = rt.session(&Agent::new("x").tool(slow), SessionId::from("a"));
    let mut turn = s.prompt("go").await.unwrap();
    let mut outcome = None;
    while let Some(e) = turn.next_event().await {
        if matches!(e, Event::ActionStarted { .. }) {
            turn.abort();
        }
        if let Event::TurnCompleted { result, .. } = e {
            outcome = Some(result);
        }
    }
    assert_eq!(outcome, Some(Err(Error::Aborted)));
    assert!(matches!(turn.wait().await, Err(Error::Aborted)));
    assert_eq!(p.requests().len(), 1);
    let entries = store.load(&SessionId::from("a")).await.unwrap();
    assert_eq!(
        kinds(&entries),
        ["header", "user", "assistant", "call", "tool"]
    );
}

#[tokio::test]
async fn turns_run_in_order() {
    let p = ScriptedProvider::new().text("1").text("2").text("3");
    let rt = runtime(&p, mem());
    let s = rt.session(&Agent::new("x"), SessionId::new());
    let t1 = s.prompt("a").await.unwrap();
    let t2 = s.prompt("b").await.unwrap();
    let t3 = s.prompt("c").await.unwrap();
    let (r3, r1, r2) = (t3.wait().await, t1.wait().await, t2.wait().await);
    assert_eq!(
        [
            r1.unwrap().into_reply().unwrap().text,
            r2.unwrap().into_reply().unwrap().text,
            r3.unwrap().into_reply().unwrap().text
        ],
        ["1", "2", "3"]
    );
    assert_eq!(texts(&p.requests()[2].messages), ["a", "1", "b", "2", "c"]);
}

/// A tool that waits until `gate` is notified.
fn gated(gate: Arc<tokio::sync::Notify>) -> Tool {
    Tool::new("wait", "waits").run_json(json!({"type":"object"}), move |_, _| {
        let g = gate.clone();
        async move {
            g.notified().await;
            Ok("waited")
        }
    })
}

/// A session a hook can reach, set once it is opened.
type Later = Arc<std::sync::OnceLock<Session>>;

#[tokio::test]
async fn a_steer_reaches_the_next_step_and_one_sent_as_the_turn_ends_continues_it() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let session: Later = Arc::default();
    let s2 = session.clone();
    // A steer sent while the model writes what would be its last reply.
    let agent = Agent::new("x")
        .tool(gated(gate.clone()))
        .on(move |e: hook::Response, _cx| {
            let s = s2.clone();
            async move {
                if e.message.text() == "first" {
                    assert!(s.get().unwrap().steer("and then this").is_some());
                }
                e
            }
        });
    let p = ScriptedProvider::new()
        .call("wait", json!({}))
        .text("first")
        .text("second");
    let rt = runtime(&p, mem());
    let s = session.get_or_init(|| rt.session(&agent, SessionId::new()));
    assert!(s.steer("too early").is_none());
    let mut turn = s.prompt("go").await.unwrap();
    let id = turn.id().to_string();
    while let Some(e) = turn.next_event().await {
        if matches!(e, Event::ActionStarted { .. }) {
            let steered = s.steer("also this").unwrap();
            assert_eq!(steered.turn, id);
            gate.notify_one();
        }
    }
    assert_eq!(
        turn.wait().await.unwrap().into_reply().unwrap().text,
        "second"
    );
    let reqs = p.requests();
    assert_eq!(reqs[1].messages.last().unwrap().text(), "also this");
    assert_eq!(reqs[2].messages.last().unwrap().text(), "and then this");
}

#[tokio::test]
async fn steer_turn_reaches_only_the_turn_it_names() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let p = ScriptedProvider::new()
        .text("one")
        .call("wait", json!({}))
        .text("two");
    let rt = runtime(&p, mem());
    let s = rt.session(&Agent::new("x").tool(gated(gate.clone())), SessionId::new());
    let first = s.prompt("a").await.unwrap();
    let old = first.id().to_string();
    first.wait().await.unwrap();
    let mut turn = s.prompt("b").await.unwrap();
    let id = turn.id().to_string();
    while let Some(e) = turn.next_event().await {
        if matches!(e, Event::ActionStarted { .. }) {
            // The ended turn's id is refused while another turn runs.
            assert!(s.steer_turn(&old, "stale").is_none());
            assert_eq!(s.steer_turn(&id, "fresh").unwrap().turn, id);
            gate.notify_one();
        }
    }
    turn.wait().await.unwrap();
    assert!(s.steer_turn(&id, "after").is_none());
    let reqs = p.requests();
    assert_eq!(reqs[2].messages.last().unwrap().text(), "fresh");
    assert!(!texts(&reqs[2].messages).contains(&"stale".to_string()));
}

#[tokio::test]
async fn a_message_sent_as_the_turn_ends_is_refused_not_lost() {
    // `turn.completed` hooks run after the turn has taken its last messages: anything steered
    // from here on must be refused, so its sender knows to start a new turn.
    let session: Later = Arc::default();
    let accepted: Arc<Mutex<Vec<bool>>> = Arc::default();
    let (s2, a2) = (session.clone(), accepted.clone());
    let agent = Agent::new("x").on(move |e: Event, _cx| {
        let (s, a) = (s2.clone(), a2.clone());
        async move {
            if matches!(e, Event::TurnCompleted { .. }) {
                a.lock()
                    .unwrap()
                    .push(s.get().unwrap().steer("late").is_some());
            }
        }
    });
    let p = ScriptedProvider::new().text("one").text("two");
    let rt = runtime(&p, mem());
    let s = session.get_or_init(|| rt.session(&agent, SessionId::new()));
    s.prompt("a").await.unwrap().wait().await.unwrap();
    assert_eq!(*accepted.lock().unwrap(), [false]);
    s.prompt("b").await.unwrap().wait().await.unwrap();
    assert_eq!(texts(&p.requests()[1].messages), ["a", "one", "b"]);
}

/// An `Input` hook that shouts, drops "drop", and records what it saw just before it.
fn shouting() -> impl Fn(hook::Input, HookCx) -> std::future::Ready<Option<hook::Input>> + Clone {
    |e: hook::Input, cx: HookCx| {
        cx.custom("seen", json!({ "text": e.text }));
        let mut e = e;
        e.text = e.text.to_uppercase();
        std::future::ready((!e.text.starts_with("DROP")).then_some(e))
    }
}

#[tokio::test]
async fn input_hooks_run_on_each_steer_with_their_records_before_it() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let p = ScriptedProvider::new().call("wait", json!({})).text("done");
    let rt = runtime(&p, mem());
    let agent = Agent::new("x").tool(gated(gate.clone())).on(shouting());
    let s = rt.session(&agent, SessionId::new());
    let mut turn = s.prompt("go").await.unwrap();
    while let Some(e) = turn.next_event().await {
        if matches!(e, Event::ActionStarted { .. }) {
            s.steer("one").unwrap();
            s.steer("drop me").unwrap();
            s.steer("two").unwrap();
            gate.notify_one();
        }
    }
    turn.wait().await.unwrap();
    // The dropped steer is left out, and the turn goes on with the others.
    let tail: Vec<String> = texts(&p.requests()[1].messages)
        .into_iter()
        .skip(3)
        .collect();
    assert_eq!(tail, ["ONE", "TWO"]);
    let entries = s.entries().await.unwrap();
    let k = kinds(&entries);
    let after_result = k.iter().rposition(|k| *k == "tool").unwrap();
    assert_eq!(
        k[after_result + 1..after_result + 6],
        ["custom", "user", "custom", "custom", "user"]
    );
}

#[tokio::test]
async fn a_continuation_passes_through_input_hooks_and_none_ends_the_turn() {
    let agent = Agent::new("x")
        .on(shouting())
        .on(|e: hook::TurnEnd, _cx| async move {
            match e.message.text().as_str() {
                "first" => hook::Next::Continue("again".into()),
                _ => hook::Next::Continue("drop it".into()),
            }
        });
    let p = ScriptedProvider::new().text("first").text("second");
    let rt = runtime(&p, mem());
    let s = rt.session(&agent, SessionId::new());
    let r = s
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    // "again" is shouted; "drop it" is dropped, which ends the turn.
    assert_eq!(r.text, "second");
    assert_eq!(p.requests().len(), 2);
    assert_eq!(p.requests()[1].messages.last().unwrap().text(), "AGAIN");
}

#[tokio::test]
async fn branch_continues_from_an_earlier_entry() {
    let p = ScriptedProvider::new().text("r1").text("r2").text("r3");
    let rt = runtime(&p, mem());
    let s = rt.session(&Agent::new("x"), SessionId::new());
    s.prompt("a").await.unwrap().wait().await.unwrap();
    s.prompt("b").await.unwrap().wait().await.unwrap();
    let entries = s.entries().await.unwrap();
    let first_reply = entries
        .iter()
        .find(|e| matches!(&e.record, Record::Message { message } if message.text() == "r1"))
        .unwrap()
        .id
        .clone();
    s.branch(Some(first_reply)).await.unwrap();
    s.prompt("c").await.unwrap().wait().await.unwrap();
    assert_eq!(texts(&p.requests()[2].messages), ["a", "r1", "c"]);
    assert_eq!(texts(&s.history().await.unwrap()), ["a", "r1", "c", "r3"]);
    assert!(s.branch(Some("nope".into())).await.is_err());
}

fn message_id(entries: &[Entry], text: &str) -> String {
    entries
        .iter()
        .find(|e| matches!(&e.record, Record::Message { message } if message.text() == text))
        .unwrap()
        .id
        .clone()
}

#[tokio::test]
async fn fork_copies_only_the_ancestry_before_the_user_message() {
    let store = mem();
    let p = ScriptedProvider::new().text("r1").text("r2").text("r3");
    let rt = runtime(&p, store.clone());
    let agent = Agent::new("x");
    let s = rt.session(&agent, SessionId::new());
    s.prompt("a").await.unwrap().wait().await.unwrap();
    s.prompt("b").await.unwrap().wait().await.unwrap();
    s.branch(None).await.unwrap();
    s.set_model("b/two").await.unwrap();
    s.set_label("original").await.unwrap();
    let original = s.entries().await.unwrap();
    let id = SessionId::new();
    let fork = s
        .fork(message_id(&original, "b"), id.clone())
        .await
        .unwrap();
    assert_eq!(fork.id(), &id);
    assert_eq!(texts(&fork.history().await.unwrap()), ["a", "r1"]);
    assert_eq!(fork.status().model.as_deref(), Some("b/two"));
    let log = fork.entries().await.unwrap();
    assert!(!kinds(&log).contains(&"branch"));
    assert!(!kinds(&log).contains(&"label"));
    assert_eq!(p.requests().len(), 2);
    fork.prompt("c").await.unwrap().wait().await.unwrap();
    assert_eq!(texts(&p.requests()[2].messages), ["a", "r1", "c"]);
    assert_eq!(s.entries().await.unwrap(), original);
    assert!(s.history().await.unwrap().is_empty());
    assert_consistent(&fork, store, &agent).await;
}

#[tokio::test]
async fn reopened_fork_keeps_only_the_selected_branch_state_and_custom_records() {
    let store = mem();
    let p = ScriptedProvider::new().text("first").text("second");
    let rt = runtime(&p, store.clone());
    let agent = Agent::new("x").on(|e: hook::Input, cx: HookCx| {
        cx.set_state("selection", &e.text);
        cx.custom("snapshot", json!(e.text));
        std::future::ready(Some(e))
    });
    let s = rt.session(&agent, SessionId::new());
    s.prompt("selected").await.unwrap().wait().await.unwrap();
    let selected = message_id(&s.entries().await.unwrap(), "selected");
    s.branch(None).await.unwrap();
    s.prompt("sibling").await.unwrap().wait().await.unwrap();

    let id = SessionId::new();
    drop(s.fork(selected, id.clone()).await.unwrap());
    let reopened = runtime(&ScriptedProvider::new(), store).session(&agent, id);
    assert_eq!(
        reopened
            .state::<String>("selection")
            .await
            .unwrap()
            .as_deref(),
        Some("selected")
    );
    let records = reopened.entries().await.unwrap();
    let snapshots: Vec<_> = records
        .iter()
        .filter_map(|e| match &e.record {
            Record::Custom { kind, data } if kind == "snapshot" => Some(data),
            _ => None,
        })
        .collect();
    assert_eq!(snapshots, [&json!("selected")]);
}

#[tokio::test]
async fn fork_at_first_user_message_starts_an_independent_root() {
    let rt = runtime(&ScriptedProvider::new().text("reply"), mem());
    let agent = Agent::new("x");
    let parent = rt.session(&agent, SessionId::new());
    let child = parent.child(&agent, SessionId::new()).await.unwrap();
    child.prompt("a").await.unwrap().wait().await.unwrap();
    let first = message_id(&child.entries().await.unwrap(), "a");
    let fork = child.fork(first, SessionId::new()).await.unwrap();
    assert_eq!(kinds(&fork.entries().await.unwrap()), ["header"]);
    assert!(fork.lineage().await.unwrap().is_none());
    assert!(fork.history().await.unwrap().is_empty());
}

#[tokio::test]
async fn fork_rejects_invalid_messages_and_occupied_ids() {
    let store = mem();
    let rt = runtime(&ScriptedProvider::new().text("reply"), store.clone());
    let agent = Agent::new("x");
    let s = rt.session(&agent, SessionId::new());
    s.prompt("a").await.unwrap().wait().await.unwrap();
    let log = s.entries().await.unwrap();
    let id = SessionId::new();
    assert!(matches!(
        s.fork("missing".into(), id.clone()).await,
        Err(Error::NoEntry(_))
    ));
    assert!(matches!(
        s.fork(message_id(&log, "reply"), id.clone()).await,
        Err(Error::NotUserMessage(_))
    ));
    assert!(store.load(&id).await.unwrap().is_empty());
    let open = rt.session(&agent, SessionId::new());
    store.append(&id, &log).await.unwrap();
    for dest in [open.id(), s.id(), &id] {
        assert!(matches!(
            s.fork(message_id(&log, "a"), dest.clone()).await,
            Err(Error::Store(e)) if e.is_conflict()
        ));
    }
    assert_eq!(store.load(&id).await.unwrap(), log);
}

#[tokio::test]
async fn fork_cleans_up_a_partial_write_and_leaves_the_source_usable() {
    let store = Arc::new(FailingStore::new(MemoryStore::new()));
    let rt = runtime(
        &ScriptedProvider::new().text("r1").text("r2"),
        store.clone(),
    );
    let s = rt.session(&Agent::new("x"), SessionId::new());
    s.prompt("a").await.unwrap().wait().await.unwrap();
    s.prompt("b").await.unwrap().wait().await.unwrap();
    let log = s.entries().await.unwrap();
    let id = SessionId::new();
    store.fail_next_append(2, 1);
    assert!(matches!(
        s.fork(message_id(&log, "b"), id.clone()).await,
        Err(Error::Store(_))
    ));
    assert!(store.load(&id).await.unwrap().is_empty());
    assert_eq!(s.entries().await.unwrap(), log);
    s.set_label("still open").await.unwrap();
}

/// Every tree entry's parent is stored, and a new runtime over the store sees what `s` sees.
async fn assert_consistent(s: &Session, store: Arc<dyn Store>, agent: &Agent) {
    let entries = store.load(s.id()).await.unwrap();
    for e in &entries {
        if let Some(parent) = &e.parent_id {
            assert!(entries.iter().any(|p| &p.id == parent), "orphan {e:?}");
        }
    }
    let reopened = runtime(&ScriptedProvider::new(), store).session(agent, s.id().clone());
    assert_eq!(
        texts(&reopened.history().await.unwrap()),
        texts(&s.history().await.unwrap())
    );
}

#[tokio::test]
async fn a_failed_append_leaves_nothing_unsaved_in_the_context() {
    let store = Arc::new(FailingStore::new(MemoryStore::new()));
    let p = ScriptedProvider::new().text("r1").text("r2");
    let rt = runtime(&p, store.clone());
    let agent = Agent::new("x");
    let s = rt.session(&agent, SessionId::new());
    s.prompt("a").await.unwrap().wait().await.unwrap();

    store.fail_next_append(1, 0);
    assert!(s.prompt("lost").await.unwrap().wait().await.is_err());
    assert_eq!(texts(&s.history().await.unwrap()), ["a", "r1"]);

    s.prompt("b").await.unwrap().wait().await.unwrap();
    assert_eq!(texts(&p.requests()[1].messages), ["a", "r1", "b"]);
    assert_consistent(&s, store, &agent).await;
}

#[tokio::test]
async fn a_partly_stored_batch_is_read_back_before_the_next_job() {
    // The assistant's call and its usage go in one batch; only the call is kept.
    let store = Arc::new(FailingStore::new(MemoryStore::new()));
    let p = ScriptedProvider::new()
        .call("lookup_order", json!({"order_id": "9"}))
        .text("after")
        .text("r2");
    let rt = runtime(&p, store.clone());
    let agent = Agent::new("x").tool(lookup());
    let s = rt.session(&agent, SessionId::new());
    // The session's first write, with its header, goes before the batch that fails.
    s.set_label("partly").await.unwrap();
    store.fail_next_append(2, 1);
    assert!(s.prompt("a").await.unwrap().wait().await.is_err());

    // The stored call is in the context, with no result: the tool never ran.
    assert_eq!(s.state::<String>("last_order").await.unwrap(), None);
    let history = s.history().await.unwrap();
    assert_eq!(history.last().unwrap().role, Role::Assistant);

    // The next turn records the call as interrupted before its prompt.
    s.prompt("b").await.unwrap().wait().await.unwrap();
    let sent = &p.requests()[1].messages;
    assert_eq!(sent.last().unwrap().text(), "b");
    assert_eq!(sent[sent.len() - 2].role, Role::Tool);
    assert_consistent(&s, store, &agent).await;
}

/// The id of the entry holding the message `text`.
fn entry_of(entries: &[Entry], text: &str) -> String {
    entries
        .iter()
        .find(|e| matches!(&e.record, Record::Message { message } if message.text() == text))
        .unwrap()
        .id
        .clone()
}

#[tokio::test]
async fn a_branch_is_where_the_session_reopens() {
    let store = mem();
    let id = SessionId::new();
    let agent = Agent::new("x");
    let p = ScriptedProvider::new().text("r1").text("r2");
    let s = runtime(&p, store.clone()).session(&agent, id.clone());
    s.prompt("a").await.unwrap().wait().await.unwrap();
    s.prompt("b").await.unwrap().wait().await.unwrap();
    let r1 = entry_of(&s.entries().await.unwrap(), "r1");
    s.branch(Some(r1.clone())).await.unwrap();
    // A setting recorded after the branch does not move where the session reopens.
    s.set_model("other").await.unwrap();
    drop(s);

    let p = ScriptedProvider::new().text("r3");
    let s = runtime(&p, store.clone()).session(&agent, id.clone());
    assert_eq!(texts(&s.history().await.unwrap()), ["a", "r1"]);
    s.prompt("c").await.unwrap().wait().await.unwrap();
    assert_eq!(texts(&p.requests()[0].messages), ["a", "r1", "c"]);
    let entries = s.entries().await.unwrap();
    let c = entries
        .iter()
        .find(|e| entry_of(&entries, "c") == e.id)
        .unwrap();
    assert_eq!(c.parent_id.as_deref(), Some(r1.as_str()));
    drop(s);

    // Entries after a branch follow on from it, and the session reopens at the last of them.
    let s = runtime(&ScriptedProvider::new(), store).session(&agent, id);
    assert_eq!(texts(&s.history().await.unwrap()), ["a", "r1", "c", "r3"]);
}

#[tokio::test]
async fn an_empty_branch_is_where_the_session_reopens() {
    let store = mem();
    let id = SessionId::new();
    let agent = Agent::new("x");
    let p = ScriptedProvider::new().text("r1");
    let s = runtime(&p, store.clone()).session(&agent, id.clone());
    s.prompt("a").await.unwrap().wait().await.unwrap();
    s.branch(None).await.unwrap();
    drop(s);

    let p = ScriptedProvider::new().text("r2");
    let s = runtime(&p, store).session(&agent, id);
    assert!(s.history().await.unwrap().is_empty());
    s.prompt("b").await.unwrap().wait().await.unwrap();
    assert_eq!(texts(&p.requests()[0].messages), ["b"]);
    let entries = s.entries().await.unwrap();
    let b = entries
        .iter()
        .find(|e| entry_of(&entries, "b") == e.id)
        .unwrap();
    assert_eq!(b.parent_id, None);
}

#[tokio::test]
async fn a_log_without_branches_reopens_at_its_last_entry() {
    let store = mem();
    let id = SessionId::from("old");
    let header = Entry::new(
        None,
        Record::Header {
            v: 1,
            agent: "x".into(),
            lineage: None,
        },
    );
    let msg = |parent: &Entry, text: &str| {
        Entry::new(
            Some(parent.id.clone()),
            Record::Message {
                message: Message::user(text),
            },
        )
    };
    let a = msg(&header, "a");
    let b = msg(&a, "b");
    let c = msg(&a, "c");
    store.append(&id, &[header, a, b, c]).await.unwrap();
    let s = runtime(&ScriptedProvider::new(), store).session(&Agent::new("x"), id);
    assert_eq!(texts(&s.history().await.unwrap()), ["a", "c"]);
}

#[tokio::test]
async fn a_session_from_a_newer_version_is_refused() {
    let store = mem();
    let id = SessionId::from("new");
    let header = Entry::new(
        None,
        Record::Header {
            v: RECORD_VERSION + 1,
            agent: "x".into(),
            lineage: None,
        },
    );
    store.append(&id, &[header]).await.unwrap();
    let s = runtime(&ScriptedProvider::new(), store).session(&Agent::new("x"), id);
    let err = s.history().await.unwrap_err().to_string();
    assert!(err.contains("newer manifatura"), "{err}");
}

/// A store that records claims and releases.
#[derive(Default)]
struct Claims {
    inner: MemoryStore,
    log: Mutex<Vec<String>>,
}

#[async_trait]
impl Store for Claims {
    async fn append(&self, session: &SessionId, entries: &[Entry]) -> Result<(), StoreError> {
        self.inner.append(session, entries).await
    }
    async fn load(&self, session: &SessionId) -> Result<Vec<Entry>, StoreError> {
        self.inner.load(session).await
    }
    async fn list(&self) -> Result<Vec<SessionMeta>, StoreError> {
        self.inner.list().await
    }
    async fn claim(&self, session: &SessionId) -> Result<(), StoreError> {
        if session.as_str() == "taken" {
            return Err(StoreError::conflict("taken elsewhere"));
        }
        self.log.lock().unwrap().push(format!("claim {session}"));
        Ok(())
    }
    async fn release(&self, session: &SessionId) {
        self.log.lock().unwrap().push(format!("release {session}"));
    }
}

#[tokio::test]
async fn a_session_claims_its_store_when_opened_and_releases_it_when_closed() {
    let store = Arc::new(Claims::default());
    let rt = runtime(&ScriptedProvider::new().text("r"), store.clone());
    let s = rt.session(&Agent::new("x"), SessionId::from("s"));
    let again = s.clone();
    s.prompt("a").await.unwrap().wait().await.unwrap();
    assert_eq!(*store.log.lock().unwrap(), ["claim s"]);
    drop(s);
    drop(again);
    for _ in 0..100 {
        if store.log.lock().unwrap().len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(*store.log.lock().unwrap(), ["claim s", "release s"]);

    // A new session claims nothing until it writes: reading it is free, writing it conflicts.
    let taken = rt.session(&Agent::new("x"), SessionId::from("taken"));
    assert_eq!(taken.history().await.unwrap(), []);
    match taken.set_label("mine").await {
        Err(Error::Store(e)) => assert!(e.is_conflict()),
        other => panic!("{other:?}"),
    }
    assert_eq!(store.log.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_session_nothing_was_written_to_leaves_nothing_in_the_store() {
    let store = mem();
    let rt = runtime(&ScriptedProvider::new().text("r"), store.clone());
    let agent = Agent::new("x").name("writer");
    let s = rt.session(&agent, SessionId::from("empty"));
    assert_eq!(s.history_so_far().await.unwrap(), []);
    assert!(s.path().await.unwrap().is_empty());
    assert_eq!(s.lineage().await.unwrap(), None);
    assert!(store.list().await.unwrap().is_empty());

    // The first record brings the header with it.
    s.prompt("a").await.unwrap().wait().await.unwrap();
    let entries = store.load(s.id()).await.unwrap();
    assert!(matches!(
        &entries[0].record,
        Record::Header { agent, .. } if agent == "writer"
    ));
    assert_eq!(
        entries
            .iter()
            .filter(|e| matches!(e.record, Record::Header { .. }))
            .count(),
        1
    );
    assert_eq!(store.list().await.unwrap().len(), 1);
}

#[tokio::test]
async fn model_and_reasoning_changes_persist() {
    let store = mem();
    let p = ScriptedProvider::new().text("1").text("2");
    let rt = runtime(&p, store.clone());
    let s = rt.session(&Agent::new("x").model("a/one"), SessionId::from("m"));
    s.prompt("x").await.unwrap().wait().await.unwrap();
    s.set_model("b/two").await.unwrap();
    s.set_reasoning(EffortChoice::Set(Effort::High))
        .await
        .unwrap();
    s.set_label("my session").await.unwrap();
    assert_eq!(s.status().model.as_deref(), Some("b/two"));
    s.prompt("y").await.unwrap().wait().await.unwrap();
    let reqs = p.requests();
    assert_eq!(
        (reqs[0].model.as_str(), reqs[1].model.as_str()),
        ("a/one", "b/two")
    );
    assert_eq!(reqs[1].reasoning, Some(Effort::High));

    let p2 = ScriptedProvider::new().text("3");
    let rt2 = runtime(&p2, store.clone());
    let s2 = rt2.session(&Agent::new("x").model("a/one"), SessionId::from("m"));
    s2.prompt("z").await.unwrap().wait().await.unwrap();
    assert_eq!(p2.requests()[0].model, "b/two");
    assert_eq!(s2.status().label.as_deref(), Some("my session"));
}

#[tokio::test]
async fn the_status_is_known_once_the_session_is_read() {
    let store = mem();
    let p = ScriptedProvider::new().text("1");
    let rt = runtime(&p, store.clone());
    let agent = Agent::new("x").model("a/one");
    let s = rt.session(&agent, SessionId::from("m"));
    // Not read yet: nothing is known.
    assert_eq!(s.status().model, None);
    s.lineage().await.unwrap();
    assert_eq!(s.status().model.as_deref(), Some("a/one"));
    s.prompt("x").await.unwrap().wait().await.unwrap();
    s.set_model("b/two").await.unwrap();

    // Opened again elsewhere: what the session recorded, from its first read, before any prompt.
    let rt2 = runtime(&ScriptedProvider::new(), store.clone());
    let s2 = rt2.session(&agent, SessionId::from("m"));
    s2.lineage().await.unwrap();
    assert_eq!(s2.status().model.as_deref(), Some("b/two"));
}

#[tokio::test]
async fn a_panicking_provider_fails_the_turn_instead_of_hanging() {
    let p = ScriptedProvider::new().with(|_| panic!("provider bug"));
    let rt = runtime(&p, mem());
    let s = rt.session(&Agent::new("x"), SessionId::new());
    let mut turn = s.prompt("go").await.unwrap();
    let r = tokio::time::timeout(Duration::from_secs(5), async {
        while turn.next_event().await.is_some() {}
        turn.wait().await
    })
    .await
    .expect("turn hung after a panic");
    assert!(
        matches!(&r, Err(Error::Panicked(p)) if p.hook.is_none()),
        "{r:?}"
    );
}

// --- Hooks: one test per event and its composition rule ------------------------------------

#[tokio::test]
async fn session_start_says_whether_the_session_existed() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let store = mem();
    for _ in 0..2 {
        let p = ScriptedProvider::new().text("ok");
        let seen = seen.clone();
        let agent = Agent::new("x").on(move |e: hook::SessionStart, _cx| {
            let seen = seen.clone();
            async move { seen.lock().unwrap().push(e.resumed) }
        });
        let rt = runtime(&p, store.clone());
        let s = rt.session(&agent, SessionId::from("ss"));
        s.prompt("hi").await.unwrap().wait().await.unwrap();
    }
    assert_eq!(*seen.lock().unwrap(), [false, true]);
}

#[tokio::test]
async fn input_hooks_chain_and_none_drops_the_prompt() {
    let p = ScriptedProvider::new().text("ok");
    let agent = Agent::new("x")
        .on(|mut e: hook::Input, _cx| async move {
            (e.text != "/ignore").then(|| {
                e.text = e.text.to_uppercase();
                e
            })
        })
        .on(|mut e: hook::Input, _cx| async move {
            e.text = format!("{}!", e.text);
            Some(e)
        });
    let rt = runtime(&p, mem());
    let s = rt.session(&agent, SessionId::new());
    let dropped = s
        .prompt("/ignore")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert!(dropped.message.is_none());
    assert!(p.requests().is_empty());
    s.prompt("hi").await.unwrap().wait().await.unwrap();
    assert_eq!(texts(&p.requests()[0].messages), ["HI!"]);
}

#[tokio::test]
async fn step_hook_adds_a_tool_once_state_is_set() {
    let escalate = Tool::new("escalate", "Escalate.").run_json(
        json!({"type":"object"}),
        |_, cx: ToolCx| async move {
            cx.set_state("escalated", true);
            Ok("escalated")
        },
    );
    let refund = echo("refund");
    let agent = Agent::new("Support.")
        .tool(escalate)
        .on(move |e: hook::Step, cx| {
            let refund = refund.clone();
            async move {
                if cx.state::<bool>("escalated").unwrap_or(false) {
                    e.tool(&refund)
                } else {
                    e
                }
            }
        });
    let p = ScriptedProvider::new()
        .call("escalate", json!({}))
        .call("refund", json!({}))
        .text("Refunded.");
    let rt = runtime(&p, mem());
    let s = rt.session(&agent, SessionId::new());
    s.prompt("refund me").await.unwrap().wait().await.unwrap();
    let names = |r: &ModelRequest| r.tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    let reqs = p.requests();
    assert_eq!(names(&reqs[0]), ["escalate"]);
    assert_eq!(names(&reqs[1]), ["escalate", "refund"]);
    // No system-delta note: that is a hook bundle's job, not the loop's.
    assert!(reqs[1].messages.iter().all(|m| m.role != Role::System));
}

#[tokio::test]
async fn context_hook_changes_the_request_not_the_session() {
    let p = ScriptedProvider::new().text("1").text("2");
    let agent = Agent::new("x").on(|mut e: hook::Context, _cx| async move {
        e.messages.retain(|m| m.role == Role::User);
        e
    });
    let rt = runtime(&p, mem());
    let s = rt.session(&agent, SessionId::new());
    s.prompt("a").await.unwrap().wait().await.unwrap();
    s.prompt("b").await.unwrap().wait().await.unwrap();
    assert_eq!(texts(&p.requests()[1].messages), ["a", "b"]);
    assert_eq!(texts(&s.history().await.unwrap()), ["a", "1", "b", "2"]);
}

#[tokio::test]
async fn request_hooks_chain_in_order() {
    let p = ScriptedProvider::new().text("ok");
    let agent = Agent::new("x")
        .on(|mut e: hook::Request, _cx| async move {
            e.request.max_tokens = Some(100);
            e
        })
        .on(|mut e: hook::Request, _cx| async move {
            e.request.max_tokens = e.request.max_tokens.map(|n| n * 2);
            e.request.system.push_str(" More.");
            e
        });
    let rt = runtime(&p, mem());
    rt.session(&agent, SessionId::new())
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    let req = &p.requests()[0];
    assert_eq!(req.max_tokens, Some(200));
    assert_eq!(req.system, "x More.");
}

#[tokio::test]
async fn model_error_fails_without_a_hook_and_the_first_retry_wins() {
    let overflow = || Response::error(ErrorKind::ContextOverflow, "prompt is too long");

    // No hook: the turn fails with the provider's error, its kind intact, and
    // `turn.completed` carries the same error.
    let p = ScriptedProvider::new().respond(overflow());
    let rt = runtime(&p, mem());
    let s = rt.session(&Agent::new("x"), SessionId::new());
    let mut turn = s.prompt("go").await.unwrap();
    let mut reported = None;
    while let Some(e) = turn.next_event().await {
        if let Event::TurnCompleted { result, .. } = e {
            reported = Some(result);
        }
    }
    let r = turn.wait().await;
    assert!(
        matches!(&r, Err(Error::Model(e)) if e.kind == ErrorKind::ContextOverflow && e.message == "prompt is too long"),
        "{r:?}"
    );
    assert_eq!(reported, Some(r.map(|_| TurnStatus::Completed)));

    // Two hooks: the first passes, the second retries.
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let a = attempts.clone();
    let agent = Agent::new("x")
        .on(|_: hook::ModelError, _cx| async { hook::Recover::Fail })
        .on(move |e: hook::ModelError, _cx| {
            let a = a.clone();
            async move {
                a.lock().unwrap().push((e.error.kind, e.attempt));
                hook::Recover::Retry
            }
        });
    let p = ScriptedProvider::new().respond(overflow()).text("fine");
    let rt2 = runtime(&p, mem());
    let s = rt2.session(&agent, SessionId::new());
    assert_eq!(
        s.prompt("go")
            .await
            .unwrap()
            .wait()
            .await
            .unwrap()
            .into_reply()
            .unwrap()
            .text,
        "fine"
    );
    assert_eq!(*attempts.lock().unwrap(), [(ErrorKind::ContextOverflow, 1)]);
}

#[tokio::test]
async fn overflow_hook_compacts_then_retries() {
    let compactor = Fixed::new("S");
    let c: Arc<dyn Compactor> = compactor.clone();
    let agent = Agent::new("x").on(move |e: hook::ModelError, cx| {
        let c = c.clone();
        async move {
            if e.error.kind == ErrorKind::ContextOverflow && e.attempt == 1 {
                cx.compact(c, None);
                hook::Recover::Retry
            } else {
                hook::Recover::Fail
            }
        }
    });
    let p = ScriptedProvider::new()
        .text("one")
        .text("two")
        .respond(Response::error(ErrorKind::ContextOverflow, "too long"))
        .text("three");
    let rt = runtime(&p, mem());
    let s = rt.session(&agent, SessionId::new());
    for m in ["a", "b"] {
        s.prompt(m).await.unwrap().wait().await.unwrap();
    }
    let mut turn = s.prompt("c").await.unwrap();
    let mut compacted = false;
    while let Some(e) = turn.next_event().await {
        compacted |= matches!(e, Event::Compacted { .. });
    }
    assert_eq!(
        turn.wait().await.unwrap().into_reply().unwrap().text,
        "three"
    );
    assert!(compacted);
    let last = p.requests().last().unwrap().clone();
    assert!(last.messages[0].text().ends_with("S"));
    assert_eq!(last.messages.last().unwrap().text(), "c");
    assert_eq!(compactor.plans.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn response_hook_changes_what_is_recorded() {
    let p = ScriptedProvider::new().text("raw");
    let agent = Agent::new("x").on(|mut e: hook::Response, _cx| async move {
        e.message = Message::assistant(format!("[{}]", e.message.text()));
        e
    });
    let rt = runtime(&p, mem());
    let s = rt.session(&agent, SessionId::new());
    assert_eq!(
        s.prompt("go")
            .await
            .unwrap()
            .wait()
            .await
            .unwrap()
            .into_reply()
            .unwrap()
            .text,
        "[raw]"
    );
    assert_eq!(texts(&s.history().await.unwrap()), ["go", "[raw]"]);
}

#[tokio::test]
async fn step_end_reports_usage_and_context() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    let mut resp = reply(vec![Content::text("ok")], StopReason::Stop);
    resp.usage.input = 1_000;
    resp.usage.output = 10;
    let p = ScriptedProvider::new().respond(resp);
    let agent = Agent::new("x")
        .context_window(8_000)
        .on(move |e: hook::StepEnd, _cx| {
            let s2 = s2.clone();
            async move {
                s2.lock()
                    .unwrap()
                    .push((e.usage.input, e.context_tokens, e.context_window))
            }
        });
    let rt = runtime(&p, mem());
    rt.session(&agent, SessionId::new())
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert_eq!(*seen.lock().unwrap(), [(1_000, 1_010, Some(8_000))]);
}

fn used(text: &str, input: u64, output: u64) -> Response {
    let mut resp = reply(vec![Content::text(text)], StopReason::Stop);
    resp.usage.input = input;
    resp.usage.output = output;
    resp
}

#[tokio::test]
async fn a_reply_cut_off_at_the_output_limit_records_why_it_stopped() {
    let thought = Content::Thinking {
        text: "so far".into(),
        native: None,
    };
    let p = ScriptedProvider::new().respond(reply(vec![thought], StopReason::Length));
    let store = mem();
    let s = runtime(&p, store.clone()).session(&Agent::new("x"), SessionId::new());
    let mut events = s.subscribe();
    s.prompt("a").await.unwrap().wait().await.unwrap();
    let mut seen = None;
    while let Ok(e) = events.try_recv() {
        if let Event::MessageAppended {
            call: Some(call), ..
        } = e
        {
            seen = Some(call.stop);
        }
    }
    assert_eq!(seen, Some(StopReason::Length));
    let stops: Vec<StopReason> = store
        .load(s.id())
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.record {
            Record::ModelCall { call } => Some(call.stop),
            _ => None,
        })
        .collect();
    assert_eq!(stops, [StopReason::Length]);
}

#[tokio::test]
async fn each_reply_records_its_model_call_and_status_measures_the_context_from_it() {
    let mut first = used("r1", 1_000, 10);
    first.usage.cost = Some(1_500_000);
    first.usage.tier = Some("fast".into());
    let p = ScriptedProvider::new()
        .respond(first)
        .respond(used("r2", 2_000, 20));
    let store = mem();
    let id = SessionId::new();
    let s = runtime(&p, store.clone()).session(&Agent::new("x"), id.clone());
    let mut events = s.subscribe();
    s.prompt("a").await.unwrap().wait().await.unwrap();
    // Right after the reply: measured, not left at the estimate the step started with.
    assert_eq!(s.status().context_tokens, 1_010);
    let mut seen = None;
    while let Ok(e) = events.try_recv() {
        if let Event::MessageAppended {
            call: Some(call), ..
        } = e
        {
            seen = Some(call);
        }
    }
    let seen = seen.expect("the reply's call");
    assert_eq!(seen.model, "scripted");
    assert_eq!(seen.usage.cost, Some(1_500_000));
    assert_eq!(seen.usage.tier.as_deref(), Some("fast"));
    s.prompt("b").await.unwrap().wait().await.unwrap();
    let entries = s.entries().await.unwrap();
    assert_eq!(
        kinds(&entries),
        [
            "header",
            "user",
            "assistant",
            "call",
            "user",
            "assistant",
            "call"
        ]
    );
    let calls: Vec<&ModelCall> = entries
        .iter()
        .filter_map(|e| match &e.record {
            Record::ModelCall { call } => Some(call),
            _ => None,
        })
        .collect();
    assert_eq!(calls[0], &seen);
    assert!(calls[0].timing.total_ms >= calls[0].timing.first_token_ms.unwrap_or(0));
    assert_eq!(s.status().context_tokens, 2_020);
    drop(s);

    // Reopened: measured from the records.
    let s = runtime(&p, store).session(&Agent::new("x"), id);
    s.history().await.unwrap();
    assert_eq!(s.status().context_tokens, 2_020);

    // Back to the first reply's call: its context.
    let first = entries
        .iter()
        .find(|e| matches!(&e.record, Record::ModelCall { call } if call.usage.input == 1_000))
        .unwrap()
        .id
        .clone();
    s.branch(Some(first)).await.unwrap();
    assert_eq!(s.status().context_tokens, 1_010);
}

#[tokio::test]
async fn a_tool_result_says_how_long_the_call_ran() {
    let slow = Tool::new("slow", "Sleeps.").run_json(json!({"type":"object"}), |_, _| async {
        tokio::time::sleep(Duration::from_millis(30)).await;
        Ok("done")
    });
    let p = ScriptedProvider::new().call("slow", json!({})).text("ok");
    let s = runtime(&p, mem()).session(&Agent::new("x").tool(slow), SessionId::new());
    let mut events = s.subscribe();
    s.prompt("go").await.unwrap().wait().await.unwrap();
    let mut ran = None;
    while let Ok(e) = events.try_recv() {
        if let Event::ActionResult { duration_ms, .. } = e {
            ran = Some(duration_ms);
        }
    }
    assert!(ran.unwrap() >= 30, "{ran:?}");
}

/// A hook event of the test's own: every hook sees it.
#[derive(Clone, Debug)]
struct Seen(String);

impl HookEvent for Seen {
    type Out = ();
    fn keep(&self) -> Option<Self> {
        Some(self.clone())
    }
    fn next(_: (), kept: Option<Self>) -> std::ops::ControlFlow<(), Self> {
        match kept {
            Some(e) => std::ops::ControlFlow::Continue(e),
            None => std::ops::ControlFlow::Break(()),
        }
    }
    fn finish(self) {}
}

#[tokio::test]
async fn a_tool_runs_the_hooks_of_an_event_its_app_defines() {
    let connect = Tool::new("connect", "Connects.").run_json(
        json!({"type":"object","properties":{"host":{"type":"string"}}}),
        |input, cx| async move {
            let host = input["host"].as_str().unwrap_or_default().to_owned();
            cx.run(Seen(host.clone())).await;
            Ok(format!("connected to {host}"))
        },
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (s1, s2) = (seen.clone(), seen.clone());
    let agent = Agent::new("x")
        .tool(connect)
        .on(move |e: Seen, _| {
            let seen = s1.clone();
            async move { seen.lock().unwrap().push(format!("one {}", e.0)) }
        })
        .on(move |e: Seen, _| {
            let seen = s2.clone();
            async move { seen.lock().unwrap().push(format!("two {}", e.0)) }
        });
    let p = ScriptedProvider::new()
        .call("connect", json!({"host": "docs.rs"}))
        .text("ok");
    let s = runtime(&p, mem()).session(&agent, SessionId::new());
    s.prompt("go").await.unwrap().wait().await.unwrap();
    assert_eq!(*seen.lock().unwrap(), ["one docs.rs", "two docs.rs"]);
}

#[tokio::test]
async fn time_a_tool_waits_on_its_hooks_is_not_counted_as_running() {
    let connect =
        Tool::new("connect", "Connects.").run_json(json!({"type":"object"}), |_, cx| async move {
            cx.run(Seen("docs.rs".into())).await;
            Ok("done")
        });
    let agent = Agent::new("x").tool(connect).on(|_: Seen, _| async {
        // A person taking their time.
        tokio::time::sleep(Duration::from_millis(300)).await;
    });
    let p = ScriptedProvider::new()
        .call("connect", json!({}))
        .text("ok");
    let s = runtime(&p, mem()).session(&agent, SessionId::new());
    let mut events = s.subscribe();
    s.prompt("go").await.unwrap().wait().await.unwrap();
    let mut ran = None;
    while let Ok(e) = events.try_recv() {
        if let Event::ActionResult { duration_ms, .. } = e {
            ran = Some(duration_ms);
        }
    }
    assert!(ran.unwrap() < 300, "{ran:?}");
}

#[tokio::test]
async fn status_estimates_the_context_as_a_step_would_before_any_reply() {
    let started = Arc::new(Mutex::new(None));
    let s2 = started.clone();
    let p = ScriptedProvider::new().text("ok");
    let agent = Agent::new("Be brief.")
        .tool(echo("echo"))
        .estimator(Quarters);
    let rt = runtime(&p, mem());
    let s = rt.session(&agent, SessionId::new());
    s.history().await.unwrap();
    let before = s.status().context_tokens;
    let mut events = s.subscribe();
    s.prompt("").await.unwrap().wait().await.unwrap();
    while let Ok(e) = events.try_recv() {
        if let Event::StepStarted { context_tokens, .. } = e {
            *s2.lock().unwrap() = Some(context_tokens);
        }
    }
    // The tools count before the first step too; the step adds only the empty message.
    let step = started.lock().unwrap().unwrap();
    assert!(before > 0, "{before}");
    assert_eq!(step - before, Quarters.message(&Message::user("")));
}

#[tokio::test]
async fn tool_call_hooks_chain_and_keep_the_models_call_id() {
    let later_saw = Arc::new(Mutex::new(Vec::new()));
    let ls = later_saw.clone();
    let agent = Agent::new("x")
        .tool(echo("counted"))
        .tool(echo("real"))
        .on(|mut e: hook::ToolCall, _cx| async move {
            if e.call.input["mode"] == "redirect" {
                e.call.name = "real".into();
                e.call.id = "changed-id".into();
            }
            e
        })
        .on(move |e: hook::ToolCall, _cx| {
            let ls = ls.clone();
            async move {
                ls.lock().unwrap().push(e.call.name.clone());
                e
            }
        });
    let p = ScriptedProvider::new()
        .calls(&[
            ("counted", json!({"mode": "redirect"})),
            ("counted", json!({})),
        ])
        .text("done");
    let rt = runtime(&p, mem());
    rt.session(&agent, SessionId::new())
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    let results: Vec<(String, String)> = p.requests()[1]
        .messages
        .last()
        .unwrap()
        .content
        .iter()
        .map(|c| match c {
            Content::ToolResult {
                call_id, output, ..
            } => (call_id.clone(), output.clone()),
            _ => unreachable!(),
        })
        .collect();
    // Redirected to another tool; the call id stays the model's.
    assert_eq!(
        results[0],
        ("call_0_0".into(), r#"real: {"mode":"redirect"}"#.into())
    );
    assert_eq!(results[1].1, "counted: {}");
    // Each hook gets the call as the one before left it.
    assert_eq!(*later_saw.lock().unwrap(), ["real", "counted"]);
}

#[tokio::test]
async fn tool_result_hooks_chain_for_every_result() {
    let agent = Agent::new("x")
        .tool(echo("a"))
        // The first hook words the failure; the next sees its words.
        .on(|mut e: hook::ToolResult, _cx| async move {
            if let Err(ToolFailure::Unknown { .. }) = &e.result {
                e.result = Ok(ToolResult::error(format!("<no {}>", e.call.name)));
            }
            e
        })
        .on(|mut e: hook::ToolResult, _cx| async move {
            if let Ok(r) = &mut e.result {
                r.output.push('!');
            }
            e
        });
    let p = ScriptedProvider::new().call("b", json!({})).text("ok");
    let rt = runtime(&p, mem());
    rt.session(&agent, SessionId::new())
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert_eq!(last_result(&p.requests()[1]), (true, "<no b>!".into()));
}

#[tokio::test]
async fn turn_end_first_continue_wins() {
    let agent = Agent::new("x")
        .on(|_: hook::TurnEnd, _cx| async { hook::Next::Done })
        .on(|e: hook::TurnEnd, _cx| async move {
            if e.message.text() == "first" {
                hook::Next::Continue("say second".into())
            } else {
                hook::Next::Done
            }
        })
        .on(|_: hook::TurnEnd, _cx| async { hook::Next::Continue("never".into()) })
        // The third hook would continue forever: a Step hook stops the turn at the fourth call.
        .on(|e: hook::Step, cx| async move {
            if cx.step() > Some(3) {
                cx.stop("enough", json!({ "at": 4 }));
            }
            e
        });
    let p = ScriptedProvider::new()
        .text("first")
        .text("second")
        .text("x");
    let rt = runtime(&p, mem());
    let s = rt.session(&agent, SessionId::new());
    // The second hook's Continue won the first round.
    let r = s.prompt("go").await.unwrap().wait().await;
    assert!(
        matches!(&r, Err(Error::Stopped(s)) if s.kind == "enough" && s.data == json!({ "at": 4 })),
        "{r:?}"
    );
    assert_eq!(p.requests().len(), 3);
    assert_eq!(
        p.requests()[1].messages.last().unwrap().text(),
        "say second"
    );
    assert_eq!(p.requests()[2].messages.last().unwrap().text(), "never");
}

#[tokio::test]
async fn runtime_hooks_run_before_agent_hooks() {
    let order = Arc::new(Mutex::new(Vec::new()));
    let (o1, o2) = (order.clone(), order.clone());
    let p = ScriptedProvider::new().text("ok");
    let rt = Runtime::builder()
        .provider(p.clone())
        .on(move |_: hook::TurnStart, _cx| {
            let o1 = o1.clone();
            async move { o1.lock().unwrap().push("runtime") }
        })
        .build();
    let agent = Agent::new("x").on(move |_: hook::TurnStart, _cx| {
        let o2 = o2.clone();
        async move { o2.lock().unwrap().push("agent") }
    });
    rt.session(&agent, SessionId::new())
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert_eq!(*order.lock().unwrap(), ["runtime", "agent"]);
}

#[tokio::test]
async fn event_hooks_see_every_event_in_order() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    let agent = Agent::new("x").tool(echo("a")).on(move |e: Event, _cx| {
        let s2 = s2.clone();
        async move {
            let v = serde_json::to_value(&e).unwrap();
            s2.lock()
                .unwrap()
                .push(v["type"].as_str().unwrap().to_string());
        }
    });
    let p = ScriptedProvider::new().call("a", json!({})).text("ok");
    let rt = runtime(&p, mem());
    rt.session(&agent, SessionId::new())
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "turn.started",
            "input.placed",
            "step.started",
            "message.appended",
            "action.started",
            "action.result",
            "message.appended",
            "step.started",
            "text.delta",
            "message.appended",
            "turn.completed"
        ]
    );
}

#[tokio::test]
async fn hook_cx_writes_state_notes_and_custom_records_at_safe_points() {
    let agent = Agent::new("x")
        .tool(echo("a"))
        .on(|e: hook::ToolCall, cx| async move {
            cx.set_state("calls", cx.state::<u32>("calls").unwrap_or(0) + 1);
            cx.note("remember the rules");
            cx.custom("audit", json!({ "tool": e.call.name }));
            e
        });
    let p = ScriptedProvider::new()
        .calls(&[("a", json!({})), ("a", json!({}))])
        .text("ok");
    let store = mem();
    let rt = runtime(&p, store.clone());
    let s = rt.session(&agent, SessionId::from("cx"));
    s.prompt("go").await.unwrap().wait().await.unwrap();
    // The second hook saw the first one's pending write.
    assert_eq!(s.state::<u32>("calls").await.unwrap(), Some(2));
    // Notes wait until the batch is recorded, so a call and its results stay together.
    let entries = store.load(&SessionId::from("cx")).await.unwrap();
    assert_eq!(
        kinds(&entries),
        [
            "header",
            "user",
            "assistant",
            "call",
            "tool",
            "state",
            "state",
            "custom",
            "custom",
            "note",
            "note",
            "assistant",
            "call"
        ]
    );
    assert_eq!(
        p.requests()[1].messages.last().unwrap().text(),
        "remember the rules"
    );
    assert!(
        !p.requests()[1]
            .messages
            .iter()
            .any(|m| m.text().contains("audit"))
    );
}

#[tokio::test]
async fn tool_custom_records_come_with_the_result_and_follow_it_in_the_tree() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    let diff = Tool::new("diff", "Diffs.").run_json(
        json!({"type":"object"}),
        |_, cx: ToolCx| async move {
            cx.custom("diff", json!({ "call_id": cx.call_id(), "hunks": 1 }));
            Ok("changed")
        },
    );
    let agent = Agent::new("x")
        .tool(diff)
        .on(|e: hook::ToolResult, cx| async move {
            cx.custom("audit", json!({ "tool": e.call.name }));
            e
        })
        .on(move |e: Event, _cx| {
            let s2 = s2.clone();
            async move {
                let seen = match e {
                    Event::Custom {
                        turn, kind, data, ..
                    } => (turn.is_empty(), kind, data),
                    e => {
                        let v = serde_json::to_value(&e).unwrap();
                        (false, v["type"].as_str().unwrap().into(), Value::Null)
                    }
                };
                s2.lock().unwrap().push(seen);
            }
        });
    let p = ScriptedProvider::new().call("diff", json!({})).text("ok");
    let store = mem();
    let rt = runtime(&p, store.clone());
    let s = rt.session(&agent, SessionId::from("tc"));
    s.prompt("go").await.unwrap().wait().await.unwrap();
    let entries = store.load(&SessionId::from("tc")).await.unwrap();
    assert_eq!(
        kinds(&entries),
        [
            "header",
            "user",
            "assistant",
            "call",
            "tool",
            "custom",
            "custom",
            "assistant",
            "call"
        ]
    );
    let call_id = p.requests()[1]
        .messages
        .iter()
        .flat_map(|m| m.tool_calls())
        .next()
        .unwrap()
        .id;
    assert_eq!(
        *seen.lock().unwrap(),
        [
            (false, "turn.started".into(), Value::Null),
            (false, "input.placed".into(), Value::Null),
            (false, "step.started".into(), Value::Null),
            (false, "message.appended".into(), Value::Null),
            (false, "action.started".into(), Value::Null),
            // A tool's record comes with its result; a hook's once it is saved.
            (
                false,
                "diff".into(),
                json!({ "call_id": call_id, "hunks": 1 })
            ),
            (false, "action.result".into(), Value::Null),
            (false, "message.appended".into(), Value::Null),
            (false, "audit".into(), json!({ "tool": "diff" })),
            (false, "step.started".into(), Value::Null),
            (false, "text.delta".into(), Value::Null),
            (false, "message.appended".into(), Value::Null),
            (false, "turn.completed".into(), Value::Null),
        ]
    );
    assert!(
        !p.requests()[1]
            .messages
            .iter()
            .any(|m| m.text().contains("hunks"))
    );
}

#[tokio::test]
async fn runtime_hooks_apply_to_sessions_a_tool_opens() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    let p = ScriptedProvider::new()
        .call("delegate", json!({}))
        .text("child")
        .text("done");
    let rt = Runtime::builder()
        .provider(p.clone())
        .on(move |_: hook::TurnStart, cx| {
            let s2 = s2.clone();
            async move { s2.lock().unwrap().push(cx.session_id().to_string()) }
        })
        .build();
    let child = Agent::new("Child.");
    let delegate = Tool::new("delegate", "Delegates.").run_json(
        json!({"type":"object"}),
        move |_, cx: ToolCx| {
            let child = child.clone();
            async move {
                let id = SessionId::from(format!("{}.c", cx.session_id()));
                let s = cx.runtime().session(&child, id);
                let turn = s.prompt("work").await.map_err(ToolError::msg)?;
                Ok(turn
                    .wait()
                    .await
                    .map_err(ToolError::msg)?
                    .into_reply()
                    .expect("reply")
                    .text)
            }
        },
    );
    let s = rt.session(&Agent::new("Lead.").tool(delegate), SessionId::from("p"));
    assert_eq!(
        s.prompt("go")
            .await
            .unwrap()
            .wait()
            .await
            .unwrap()
            .into_reply()
            .unwrap()
            .text,
        "done"
    );
    assert_eq!(*seen.lock().unwrap(), ["p", "p.c"]);
}

// --- Compaction ---------------------------------------------------------------------------

/// A token every four bytes of a message's JSON, and of a prompt with its tools, plus 4 a
/// message.
struct Quarters;

impl Estimator for Quarters {
    fn message(&self, m: &Message) -> u64 {
        serde_json::to_string(m).unwrap().len() as u64 / 4 + 4
    }
    fn prompt(&self, system: &str, tools: &[ToolSpec]) -> u64 {
        (system.len() + serde_json::to_string(tools).unwrap().len()) as u64 / 4
    }
}

#[tokio::test]
async fn compaction_never_runs_by_itself() {
    let p = ScriptedProvider::new()
        .fallback(|_| reply(vec![Content::text("word ".repeat(2_000))], StopReason::Stop));
    let rt = runtime(&p, mem());
    let agent = Agent::new("x").context_window(2_000).estimator(Quarters);
    let s = rt.session(&agent, SessionId::new());
    for i in 0..5 {
        s.prompt(format!("turn {i}"))
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();
    }
    assert_eq!(s.history().await.unwrap().len(), 10);
    assert!(s.status().context_tokens > 2_000);
}

#[tokio::test]
async fn manual_compact_plans_with_pi_cut_rules_and_focus() {
    let long = "a long answer. ".repeat(50);
    let p = ScriptedProvider::new()
        .text(&long)
        .call("a", json!({}))
        .text(&long)
        .text("3");
    let rt = runtime(&p, mem());
    let agent = Agent::new("x").tool(echo("a")).estimator(Quarters);
    let s = rt.session(&agent, SessionId::new());
    s.prompt("first").await.unwrap().wait().await.unwrap();
    s.prompt("second").await.unwrap().wait().await.unwrap();
    let c = Fixed::new("focused summary");
    let r = s.compact(c.clone(), Some("the API".into())).await.unwrap();
    assert!(r.summarized && r.tokens_after < r.tokens_before);
    let plans = c.plans.lock().unwrap().clone();
    assert_eq!(plans[0].focus.as_deref(), Some("the API"));
    assert!(plans[0].previous_summary.is_none());
    // The cut never ends between a call and its result.
    assert_ne!(plans[0].messages.last().unwrap().role, Role::Assistant);
    let h = s.history().await.unwrap();
    assert!(h[0].text().ends_with("focused summary"));

    // A second compaction hands over the previous summary.
    s.prompt("third").await.unwrap().wait().await.unwrap();
    let c2 = Fixed::new("again");
    assert!(s.compact(c2.clone(), None).await.unwrap().summarized);
    let plans = c2.plans.lock().unwrap().clone();
    assert_eq!(
        plans[0].previous_summary.as_deref(),
        Some("focused summary")
    );
    assert!(plans[0].messages[0].text().ends_with("focused summary"));
}

#[tokio::test]
async fn failed_compaction_keeps_custom_records_outside_history() {
    struct Failed;
    #[async_trait]
    impl Compactor for Failed {
        fn keep_recent_tokens(&self, _: u64) -> u64 {
            0
        }
        async fn summarize(
            &self,
            _: &CompactPlan,
            cx: &CompactCx,
        ) -> Result<String, CompactionError> {
            cx.custom("attempt", 1);
            cx.custom("attempt", 2);
            Err(CompactionError::Compactor("cut off".into()))
        }
    }
    let p = ScriptedProvider::new().text("one").text("two");
    let rt = runtime(&p, mem());
    let s = rt.session(&Agent::new("x"), SessionId::new());
    for input in ["a", "b"] {
        s.prompt(input).await.unwrap().wait().await.unwrap();
    }
    let before = s.history().await.unwrap();
    assert!(matches!(
        s.compact(Arc::new(Failed), None).await,
        Err(Error::Compaction(_))
    ));
    let entries = s.entries().await.unwrap();
    let attempts: Vec<_> = entries
        .iter()
        .filter_map(|e| match &e.record {
            Record::Custom { kind, data } if kind == "attempt" => Some(data.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(attempts, [json!(1), json!(2)]);
    assert_eq!(s.history().await.unwrap(), before);
}

#[tokio::test]
async fn before_compact_can_cancel_or_supply_the_summary() {
    let cancel = Arc::new(AtomicBool::new(true));
    let c2 = cancel.clone();
    let done = Arc::new(Mutex::new(Vec::new()));
    let d2 = done.clone();
    let agent = Agent::new("x")
        .on(move |e: hook::BeforeCompact, _cx| {
            let c2 = c2.clone();
            async move {
                if c2.load(Ordering::SeqCst) {
                    hook::CompactDecision::Cancel
                } else if e.plan.focus.as_deref() == Some("mine") {
                    hook::CompactDecision::Summary("from the hook".into())
                } else {
                    hook::CompactDecision::Proceed(e)
                }
            }
        })
        .on(move |e: hook::Compacted, _cx| {
            let d2 = d2.clone();
            async move { d2.lock().unwrap().push(e.summary) }
        });
    let p = ScriptedProvider::new().text("1").text("2");
    let rt = runtime(&p, mem());
    let s = rt.session(&agent, SessionId::new());
    s.prompt("a").await.unwrap().wait().await.unwrap();
    s.prompt("b").await.unwrap().wait().await.unwrap();

    let c = Fixed::new("compactor");
    let r = s.compact(c.clone(), None).await.unwrap();
    assert!(!r.summarized);
    cancel.store(false, Ordering::SeqCst);
    let r = s.compact(c.clone(), Some("mine".into())).await.unwrap();
    assert!(r.summarized);
    assert!(c.plans.lock().unwrap().is_empty());
    assert_eq!(*done.lock().unwrap(), ["from the hook"]);
    assert!(
        s.history().await.unwrap()[0]
            .text()
            .ends_with("from the hook")
    );
}

#[tokio::test]
async fn compacting_a_short_session_does_nothing() {
    let p = ScriptedProvider::new().text("1");
    let rt = runtime(&p, mem());
    let s = rt.session(&Agent::new("x"), SessionId::new());
    s.prompt("a").await.unwrap().wait().await.unwrap();
    let r = s.compact(Fixed::new("S"), None).await.unwrap();
    assert!(!r.summarized);
}

#[tokio::test]
async fn a_hook_can_stop_the_turn_before_the_model_is_called() {
    let p = ScriptedProvider::new().text("never");
    let agent = Agent::new("x").on(|e: hook::Step, cx| async move {
        assert!(cx.state_map().is_empty());
        cx.stop("script_error", json!({ "file": "agent.lua" }));
        // The first stop wins.
        cx.stop("later", json!(null));
        e
    });
    let rt = runtime(&p, mem());
    let r = rt
        .session(&agent, SessionId::new())
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await;
    assert!(
        matches!(&r, Err(Error::Stopped(s)) if s.kind == "script_error" && s.data == json!({ "file": "agent.lua" })),
        "{r:?}"
    );
    assert!(p.requests().is_empty());
}

#[tokio::test]
async fn a_text_tool_gets_the_text_however_it_arrives() {
    let echo = Tool::new("note", "Keep a note.")
        .grammar(Grammar::regex("[a-z ]+"))
        .run_text(|text: String, _cx| async move { Ok(format!("noted: {text}")) });
    assert_eq!(
        echo.spec().format,
        ToolFormat::Text {
            grammar: Some(Grammar::regex("[a-z ]+"))
        }
    );
    assert_eq!(echo.spec().input_schema, text_input_schema());

    let cx = || ToolCx::detached("c1");
    let r = echo
        .call(json!({ "input": "buy milk" }), cx())
        .await
        .unwrap();
    assert_eq!((r.output.as_str(), r.is_error), ("noted: buy milk", false));
    let r = echo.call(json!("buy bread"), cx()).await.unwrap();
    assert_eq!(r.output, "noted: buy bread", "a bare string is the text");
    let r = echo.call(json!({ "text": "x" }), cx()).await;
    assert_eq!(r, Err(ToolFailure::InvalidInput { error: None }));

    let json_tool =
        Tool::new("t", "d").run_json(json!({"type": "object"}), |_, _| async { Ok("") });
    assert!(json_tool.spec().format.is_json());
}

#[test]
fn efforts_read_their_api_names() {
    for e in Effort::ALL {
        assert_eq!(Effort::parse(e.as_str()), Some(e));
    }
    assert_eq!(Effort::parse("Off"), Some(Effort::Off));
    assert_eq!(Effort::parse("XHIGH"), Some(Effort::XHigh));
    assert_eq!(serde_json::to_value(Effort::XHigh).unwrap(), json!("xhigh"));
    assert_eq!(Effort::parse("extreme"), None);
}

#[tokio::test]
async fn the_path_follows_the_current_branch() {
    let p = ScriptedProvider::new()
        .text("one")
        .text("two")
        .text("three");
    let rt = runtime(&p, mem());
    let s = rt.session(&Agent::new("t").model("m"), SessionId::new());
    s.prompt("a").await.unwrap().wait().await.unwrap();
    s.prompt("b").await.unwrap().wait().await.unwrap();
    let texts = |path: &[Entry]| -> Vec<String> {
        path.iter()
            .filter_map(|e| match &e.record {
                Record::Message { message } => Some(message.text()),
                _ => None,
            })
            .collect()
    };
    let path = s.path().await.unwrap();
    assert_eq!(texts(&path), ["a", "one", "b", "two"]);
    // Back to before "b": the next prompt starts a branch beside it.
    let one = path
        .iter()
        .find(|e| texts(std::slice::from_ref(e)) == ["one"])
        .unwrap()
        .id
        .clone();
    s.branch(Some(one)).await.unwrap();
    assert_eq!(texts(&s.path().await.unwrap()), ["a", "one"]);
    let so_far: Vec<String> = s
        .history_so_far()
        .await
        .unwrap()
        .iter()
        .map(Message::text)
        .collect();
    assert_eq!(so_far, ["a", "one"]);
    s.prompt("c").await.unwrap().wait().await.unwrap();
    assert_eq!(texts(&s.path().await.unwrap()), ["a", "one", "c", "three"]);
    assert_eq!(
        texts(&s.entries().await.unwrap()).len(),
        6,
        "the other branch stays in the session"
    );
}

#[tokio::test]
async fn what_is_recorded_so_far_is_read_while_a_turn_runs() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let g = gate.clone();
    let wait = Tool::new("wait", "waits").run_json(json!({"type":"object"}), move |_, _| {
        let g = g.clone();
        async move {
            g.notified().await;
            Ok("waited")
        }
    });
    let p = ScriptedProvider::new().call("wait", json!({})).text("done");
    let store = mem();
    let rt = runtime(&p, store.clone());
    let s = rt.session(&Agent::new("x").tool(wait), SessionId::new());
    let mut turn = s.prompt("go").await.unwrap();
    while let Some(e) = turn.next_event().await {
        if matches!(e, Event::ActionStarted { .. }) {
            // `history` would wait for the turn; this reads what the store has now.
            let so_far = s.history_so_far().await.unwrap();
            assert_eq!(so_far[0].text(), "go");
            assert_eq!(so_far.len(), 2, "the prompt and the call");
            gate.notify_one();
        }
    }
    turn.wait().await.unwrap();
    // A handle on another runtime, never used, reads the session from its last entry.
    let other = runtime(&ScriptedProvider::new(), store);
    let texts: Vec<String> = other
        .session(&Agent::new("x"), s.id().clone())
        .history_so_far()
        .await
        .unwrap()
        .iter()
        .map(Message::text)
        .collect();
    assert_eq!(texts.last().unwrap(), "done");
}

#[tokio::test]
async fn the_status_tells_what_the_session_recorded_from_what_it_inherits() {
    let p = ScriptedProvider::new().text("one").text("two");
    let store = mem();
    let rt = runtime(&p, store.clone());
    let agent = Agent::new("x").model("m").reasoning(Effort::Low);
    let s = rt.session(&agent, SessionId::new());
    s.prompt("a").await.unwrap().wait().await.unwrap();
    let status = s.status();
    assert_eq!(status.model.as_deref(), Some("m"));
    assert_eq!(status.reasoning, Some(Effort::Low));
    assert_eq!(
        (status.session_model, status.session_reasoning),
        (None, None)
    );

    s.set_model("n").await.unwrap();
    s.set_reasoning(EffortChoice::Set(Effort::High))
        .await
        .unwrap();
    // Resumed elsewhere, the session's own choice is what it reports and uses.
    let other = runtime(&p, store);
    let again = other.session(&agent, s.id().clone());
    again.history().await.unwrap();
    let status = again.status();
    assert_eq!(status.session_model.as_deref(), Some("n"));
    assert_eq!(
        status.session_reasoning,
        Some(EffortChoice::Set(Effort::High))
    );
    assert_eq!(status.model.as_deref(), Some("n"));
    again.prompt("b").await.unwrap().wait().await.unwrap();
    let last = p.requests().last().unwrap().clone();
    assert_eq!(
        (last.model.as_str(), last.reasoning),
        ("n", Some(Effort::High))
    );
}

#[tokio::test]
async fn provider_state_goes_back_only_to_the_model_that_wrote_it() {
    let thought = |text: &str, sig: &str| {
        reply(
            vec![
                Content::Thinking {
                    text: text.into(),
                    native: Some(Native::new(sig)),
                },
                Content::text("ok"),
            ],
            StopReason::Stop,
        )
    };
    let p = ScriptedProvider::new()
        .respond(thought("seen", "sig-1"))
        .respond(thought("", "hidden"))
        .text("a")
        .text("b");
    let rt = runtime(&p, mem());
    let s = rt.session(&Agent::new("x").model("m"), SessionId::new());
    for ask in ["one", "two", "three"] {
        s.prompt(ask).await.unwrap().wait().await.unwrap();
    }
    let thinking = |req: &ModelRequest| -> Vec<(String, Option<String>)> {
        req.messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|c| match c {
                Content::Thinking { text, native } => Some((
                    text.clone(),
                    native.as_ref().map(|n| n.as_str().unwrap().to_string()),
                )),
                _ => None,
            })
            .collect()
    };
    // The model that wrote it gets it all back, and its origin is stored with it.
    assert_eq!(
        thinking(&p.requests()[2]),
        [
            ("seen".to_string(), Some("sig-1".to_string())),
            (String::new(), Some("hidden".to_string()))
        ]
    );
    let stored = s.history().await.unwrap();
    let Content::Thinking { native, .. } = &stored[1].content[0] else {
        panic!("{stored:?}")
    };
    assert_eq!(native.as_ref().unwrap().origin.as_deref(), Some("m"));

    // Another model gets the readable text only; hidden reasoning is left out.
    s.set_model("n").await.unwrap();
    s.prompt("four").await.unwrap().wait().await.unwrap();
    assert_eq!(thinking(&p.requests()[3]), [("seen".to_string(), None)]);
}

#[tokio::test]
async fn an_effort_changed_mid_session_is_marked_where_it_changed() {
    let p =
        ScriptedProvider::new().fallback(|_| reply(vec![Content::text("ok")], StopReason::Stop));
    let store = mem();
    let rt = runtime(&p, store.clone());
    let agent = Agent::new("x").model("m").reasoning(Effort::Low);
    let s = rt.session(&agent, SessionId::new());
    s.prompt("one").await.unwrap().wait().await.unwrap();
    s.set_reasoning(EffortChoice::Set(Effort::High))
        .await
        .unwrap();
    s.set_reasoning(EffortChoice::Set(Effort::High))
        .await
        .unwrap();
    s.prompt("two").await.unwrap().wait().await.unwrap();
    let last = p.requests().last().unwrap().clone();
    assert_eq!(last.reasoning, Some(Effort::High));
    let shape: Vec<String> = last
        .messages
        .iter()
        .map(|m| match &m.content[0] {
            Content::EffortChange { from, to } => format!("{from:?}->{to:?}"),
            _ => m.text(),
        })
        .collect();
    assert_eq!(shape, ["one", "ok", "Some(Low)->Some(High)", "two"]);
    // The marker is for requests only: the session stores none.
    assert_eq!(s.history().await.unwrap().len(), 4);

    // Reopened, the change is where it was: a request never moves one.
    let again = runtime(&p, store).session(&agent, s.id().clone());
    again.prompt("three").await.unwrap().wait().await.unwrap();
    let reopened = p.requests().last().unwrap().clone();
    assert_eq!(reopened.messages[..4], last.messages[..4]);
}

#[tokio::test]
async fn a_session_goes_back_to_the_models_default_effort() {
    let p =
        ScriptedProvider::new().fallback(|_| reply(vec![Content::text("ok")], StopReason::Stop));
    let store = mem();
    let agent = Agent::new("x").model("m").reasoning(Effort::Low);
    let s = runtime(&p, store.clone()).session(&agent, SessionId::new());
    s.prompt("one").await.unwrap().wait().await.unwrap();
    // The model's default, over the agent's effort: none is sent.
    s.set_reasoning(EffortChoice::Default).await.unwrap();
    s.prompt("two").await.unwrap().wait().await.unwrap();
    let last = p.requests().last().unwrap().clone();
    assert_eq!(last.reasoning, None);
    assert!(matches!(
        last.messages[2].content[0],
        Content::EffortChange {
            from: Some(Effort::Low),
            to: None
        }
    ));
    assert_eq!(s.status().session_reasoning, Some(EffortChoice::Default));
    assert_eq!(s.status().reasoning, None);

    // Reopened, the choice holds.
    let again = runtime(&p, store).session(&agent, s.id().clone());
    again.prompt("three").await.unwrap().wait().await.unwrap();
    assert_eq!(p.requests().last().unwrap().reasoning, None);
    assert_eq!(
        again.status().session_reasoning,
        Some(EffortChoice::Default)
    );
}

#[test]
fn a_model_change_tells_unchanged_from_the_default() {
    let read = |v: serde_json::Value| match serde_json::from_value::<Record>(v).unwrap() {
        Record::ModelChange { reasoning, .. } => reasoning,
        _ => panic!(),
    };
    assert_eq!(read(json!({"type": "model_change", "model": "m"})), None);
    assert_eq!(
        read(json!({"type": "model_change", "reasoning": null})),
        Some(EffortChoice::Default)
    );
    assert_eq!(
        read(json!({"type": "model_change", "reasoning": "high"})),
        Some(EffortChoice::Set(Effort::High))
    );
    let default = Record::ModelChange {
        model: None,
        reasoning: Some(EffortChoice::Default),
    };
    assert_eq!(
        serde_json::to_value(&default).unwrap()["reasoning"],
        json!(null)
    );
}

#[tokio::test]
async fn an_effort_the_model_does_not_take_fails_before_it_is_sent() {
    let efforts = Reasoning::Efforts(vec![Effort::Low, Effort::High]);
    let p = ScriptedProvider::new()
        .model(
            ModelInfo::new("m")
                .context_window(1_000)
                .max_output(100)
                .reasoning(efforts),
        )
        .text("ok");
    let rt = runtime(&p, mem());
    let agent = Agent::new("x").model("m").reasoning(Effort::Off);
    let s = rt.session(&agent, SessionId::new());
    let Err(Error::Model(e)) = s.prompt("a").await.unwrap().wait().await else {
        panic!("the turn should fail")
    };
    assert_eq!(e.kind, ErrorKind::InvalidRequest);
    assert_eq!(e.message, "m does not take effort none; it takes low, high");
    assert!(p.requests().is_empty());

    // The model's default is always allowed.
    let agent = Agent::new("x").model("m");
    let s = rt.session(&agent, SessionId::new());
    let reply = s.prompt("a").await.unwrap().wait().await.unwrap();
    assert_eq!(reply.to_string(), "ok");
    assert_eq!(p.requests()[0].reasoning, None);
}

#[test]
fn an_agent_can_be_rebuilt_with_other_instructions_and_tools() {
    let tool = |name: &str, about: &str| {
        Tool::new(name, about).run_json(json!({"type": "object"}), |_, _| async { Ok("x") })
    };
    let agent = Agent::new("old")
        .tool(tool("a", "First."))
        .tool(tool("b", "B."));
    let agent = agent
        .with_instructions("new")
        .with_tool(tool("a", "Second."))
        .with_tool(tool("c", "C."))
        .without_tool("b");
    assert_eq!(agent.instructions(), "new");
    let tools: Vec<(&str, &str)> = agent
        .tool_list()
        .iter()
        .map(|t| (t.name(), t.spec().description.as_str()))
        .collect();
    assert_eq!(tools, [("a", "Second."), ("c", "C.")]);
}

// Model calls that fail on purpose.

fn retry_once() -> Agent {
    Agent::new("x").on(|e: hook::ModelError, _cx| async move {
        if e.attempt == 1 {
            hook::Recover::Retry
        } else {
            hook::Recover::Fail
        }
    })
}

#[tokio::test]
async fn a_stream_that_breaks_and_is_retried_records_only_the_second_answer() {
    let p = ScriptedProvider::new()
        .breaks_after("Here is the pl", "connection reset")
        .text("Here is the plan.");
    let rt = runtime(&p, mem());
    let s = rt.session(&retry_once(), SessionId::new());
    let mut turn = s.prompt("plan it").await.unwrap();
    let mut seen = Vec::new();
    while let Some(e) = turn.next_event().await {
        match e {
            Event::StepStarted { step, .. } => seen.push(format!("step {step}")),
            Event::TextDelta { text, .. } => seen.push(text),
            _ => {}
        }
    }
    assert_eq!(
        turn.wait().await.unwrap().into_reply().unwrap().text,
        "Here is the plan."
    );
    assert_eq!(
        texts(&s.history().await.unwrap()),
        ["plan it", "Here is the plan."]
    );
    // Pinned until exact state adds `message.dropped`: the first attempt's text streams, and
    // only the step starting again says it was dropped.
    assert_eq!(
        seen,
        ["step 1", "Here is the pl", "step 1", "Here is the plan."]
    );
}

#[tokio::test]
async fn a_stream_that_ends_without_a_response_fails_the_turn() {
    let p = ScriptedProvider::new().ends_after("Here is");
    let rt = runtime(&p, mem());
    let s = rt.session(&Agent::new("x"), SessionId::new());
    let r = s.prompt("go").await.unwrap().wait().await;
    assert!(
        matches!(&r, Err(Error::Model(e)) if e.message.contains("ended without a final response")),
        "{r:?}"
    );
    assert_eq!(texts(&s.history().await.unwrap()), ["go"]);
}

#[tokio::test]
async fn an_abort_stops_a_model_call_that_never_answers() {
    let p = ScriptedProvider::new().hangs();
    let rt = runtime(&p, mem());
    let s = rt.session(&Agent::new("x"), SessionId::new());
    let mut turn = s.prompt("go").await.unwrap();
    while let Some(e) = turn.next_event().await {
        if matches!(e, Event::StepStarted { .. }) {
            turn.abort();
        }
    }
    let r = tokio::time::timeout(Duration::from_secs(5), turn.wait())
        .await
        .expect("the abort ended the call");
    assert!(matches!(r, Err(Error::Aborted)), "{r:?}");
}

#[tokio::test]
async fn a_hook_that_stops_and_aborts_the_turn_ends_it_as_stopped() {
    // A hook cuts a running call short: it stops the turn and aborts it, and the abort
    // reaches the loop first.
    let agent = Agent::new("x").on(|e: Event, cx: HookCx| async move {
        if matches!(e, Event::StepStarted { .. }) {
            cx.stop("access_revoked", json!(null));
            cx.abort().abort();
        }
    });
    let p = ScriptedProvider::new().hangs();
    let rt = runtime(&p, mem());
    let s = rt.session(&agent, SessionId::new());
    let r = tokio::time::timeout(Duration::from_secs(5), async {
        s.prompt("go").await.unwrap().wait().await
    })
    .await
    .unwrap();
    assert!(
        matches!(&r, Err(Error::Stopped(s)) if s.kind == "access_revoked"),
        "{r:?}"
    );
}

// Tools that fail on purpose.

/// The results the session recorded for its tool calls, in order.
async fn results(s: &Session) -> Vec<(bool, String)> {
    s.history()
        .await
        .unwrap()
        .iter()
        .flat_map(|m| m.content.clone())
        .filter_map(|c| match c {
            Content::ToolResult {
                output, is_error, ..
            } => Some((is_error, output)),
            _ => None,
        })
        .collect()
}

/// A `ToolResult` hook that keeps every failure it sees and words none of them.
fn failures() -> (Hooks, Arc<Mutex<Vec<ToolFailure>>>) {
    let seen: Arc<Mutex<Vec<ToolFailure>>> = Arc::default();
    let s = seen.clone();
    let hooks = Hooks::new().on(move |e: hook::ToolResult, _cx| {
        let s = s.clone();
        async move {
            if let Err(f) = &e.result {
                s.lock().unwrap().push(f.clone());
            }
            e
        }
    });
    (hooks, seen)
}

#[tokio::test]
async fn a_tool_that_panics_gives_an_error_result_and_the_turn_goes_on() {
    let p = ScriptedProvider::new()
        .call("broken", json!({}))
        .text("carried on");
    let rt = runtime(&p, mem());
    let (seen, failed) = failures();
    let agent = Agent::new("x")
        .tool(manifatura_testing::tools::panics("broken"))
        .hooks(seen);
    let s = rt.session(&agent, SessionId::new());
    let r = s
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(r.text, "carried on");
    assert_eq!(
        *failed.lock().unwrap(),
        [ToolFailure::Panicked {
            message: "the tool broke".into()
        }]
    );
    // No hook worded it: the model reads an error with no text.
    assert_eq!(results(&s).await, [(true, String::new())]);
}

#[tokio::test]
async fn a_tool_that_ignores_the_abort_doesnt_hold_the_turn() {
    let p = ScriptedProvider::new().call("stuck", json!({}));
    let rt = runtime(&p, mem());
    let agent = Agent::new("x")
        .tool(manifatura_testing::tools::ignores_abort(
            "stuck",
            Duration::from_secs(600),
        ))
        .abort_grace(Duration::from_millis(50));
    let (seen, failed) = failures();
    let s = rt.session(&agent.hooks(seen), SessionId::new());
    let mut turn = s.prompt("go").await.unwrap();
    let r = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(e) = turn.next_event().await {
            if matches!(e, Event::ActionStarted { .. }) {
                turn.abort();
            }
        }
        turn.wait().await
    })
    .await
    .expect("the turn ended within the grace period");
    assert!(matches!(r, Err(Error::Aborted)), "{r:?}");
    assert_eq!(*failed.lock().unwrap(), [ToolFailure::Interrupted]);
    assert_eq!(results(&s).await, [(true, String::new())]);
}

#[tokio::test]
async fn without_a_grace_period_an_aborted_turn_waits_for_its_tools() {
    let p = ScriptedProvider::new().call("slow", json!({}));
    let rt = runtime(&p, mem());
    let agent = Agent::new("x").tool(manifatura_testing::tools::ignores_abort(
        "slow",
        Duration::from_millis(100),
    ));
    let s = rt.session(&agent, SessionId::new());
    let mut turn = s.prompt("go").await.unwrap();
    while let Some(e) = turn.next_event().await {
        if matches!(e, Event::ActionStarted { .. }) {
            turn.abort();
        }
    }
    assert!(matches!(turn.wait().await, Err(Error::Aborted)));
    assert_eq!(results(&s).await, [(false, "finished anyway".to_string())]);
}

#[tokio::test]
async fn an_abort_during_a_parallel_batch_keeps_what_finished_and_marks_the_rest() {
    let quick =
        Tool::new("quick", "quick").run_json(json!({"type":"object"}), |_, _| async { Ok("done") });
    let p = ScriptedProvider::new().calls(&[
        ("quick", json!({})),
        ("polite", json!({})),
        ("stuck", json!({})),
    ]);
    let rt = runtime(&p, mem());
    let agent = Agent::new("x")
        .tool(quick)
        .tool(manifatura_testing::tools::waits_for_abort("polite"))
        .tool(manifatura_testing::tools::ignores_abort(
            "stuck",
            Duration::from_secs(600),
        ))
        .abort_grace(Duration::from_millis(50));
    let s = rt.session(&agent, SessionId::new());
    let mut turn = s.prompt("go").await.unwrap();
    let mut finished = 0;
    while let Some(e) = turn.next_event().await {
        // Abort once the quick call has its result.
        if matches!(e, Event::ActionResult { .. }) {
            finished += 1;
            if finished == 1 {
                turn.abort();
            }
        }
    }
    assert!(matches!(turn.wait().await, Err(Error::Aborted)));
    let recorded = results(&s).await;
    assert_eq!(recorded[0], (false, "done".to_string()));
    assert_eq!(recorded[1], (false, "stopped".to_string()));
    assert_eq!(recorded[2], (true, String::new()));
}

#[tokio::test]
async fn an_env_error_is_the_tools_error_result_not_a_failed_turn() {
    // The default env refuses every file operation.
    let read =
        Tool::new("read", "read").run_json(json!({"type":"object"}), |_, cx: ToolCx| async move {
            let bytes = cx.env().read(std::path::Path::new("notes.txt")).await?;
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        });
    let p = ScriptedProvider::new().call("read", json!({})).text("ok");
    let rt = runtime(&p, mem());
    let s = rt.session(&Agent::new("x").tool(read), SessionId::new());
    assert_eq!(
        s.prompt("go")
            .await
            .unwrap()
            .wait()
            .await
            .unwrap()
            .into_reply()
            .unwrap()
            .text,
        "ok"
    );
    let recorded = results(&s).await;
    assert!(recorded[0].0, "{recorded:?}");
}

// Hooks that panic.

#[tokio::test]
async fn a_hook_that_panics_in_a_turn_fails_it_and_the_session_goes_on() {
    let agent = Agent::new("x").on(|e: hook::Step, _cx| async move {
        if e.instructions == "x" {
            panic!("step hook broke");
        }
        e
    });
    let p = ScriptedProvider::new().text("fine");
    let rt = runtime(&p, mem());
    let s = rt.session(&agent, SessionId::new());
    let r = s.prompt("go").await.unwrap().wait().await;
    assert!(
        matches!(&r, Err(Error::Panicked(p)) if p.hook.as_deref() == Some("Step") && p.message == "step hook broke"),
        "{r:?}"
    );
    // The next job runs.
    s.set_label("still here").await.unwrap();
}

#[tokio::test]
async fn a_tool_result_hook_that_panics_fails_the_turn() {
    let agent = Agent::new("x")
        .tool(echo("echo"))
        .on(|_: hook::ToolResult, _cx| async move {
            panic!("result hook broke");
            #[allow(unreachable_code)]
            hook::ToolResult::new(unreachable!(), unreachable!())
        });
    let p = ScriptedProvider::new()
        .call("echo", json!({}))
        .text("never");
    let rt = runtime(&p, mem());
    let s = rt.session(&agent, SessionId::new());
    let r = s.prompt("go").await.unwrap().wait().await;
    assert!(
        matches!(&r, Err(Error::Panicked(p)) if p.hook.as_deref() == Some("ToolResult")),
        "{r:?}"
    );
    assert_eq!(p.requests().len(), 1);
}

#[tokio::test]
async fn a_hook_that_panics_outside_a_turn_closes_the_session_with_why() {
    let agent = Agent::new("x").on(|_: hook::SessionStart, _cx| async move {
        panic!("start hook broke");
    });
    let p = ScriptedProvider::new().text("never");
    let rt = runtime(&p, mem());
    let s = rt.session(&agent, SessionId::new());
    fn closed<T>(r: &Result<T, Error>) -> bool {
        matches!(r, Err(Error::Closed(Some(p)))
            if p.hook.as_deref() == Some("SessionStart") && p.message == "start hook broke")
    }
    for _ in 0..2 {
        let r = tokio::time::timeout(Duration::from_secs(5), async {
            s.prompt("go").await.unwrap().wait().await
        })
        .await
        .expect("no hang");
        assert!(closed(&r), "{r:?}");
    }
    let r = s.set_label("x").await;
    assert!(closed(&r), "{r:?}");
    assert!(p.requests().is_empty());
}

#[tokio::test]
async fn a_tool_that_wraps_another_passes_its_failure_on() {
    #[derive(Deserialize, JsonSchema)]
    struct Path {
        #[allow(dead_code)]
        path: String,
    }
    let inner = Tool::new("read", "Reads.").run(|_: Path, _| async { Ok("read") });
    let wrapper = Tool::new("logged", "Reads, logged.").run_json(
        json!({"type": "object"}),
        move |input: Value, cx: ToolCx| {
            let inner = inner.clone();
            async move { Ok::<_, ToolError>(inner.call(input, cx).await) }
        },
    );
    let failed = wrapper.call(json!({}), ToolCx::detached("c")).await;
    assert!(
        matches!(failed, Err(ToolFailure::InvalidInput { .. })),
        "{failed:?}"
    );
    let read = wrapper
        .call(json!({"path": "a"}), ToolCx::detached("c"))
        .await
        .unwrap();
    assert_eq!(read.output, "read");
}

#[tokio::test]
async fn a_tool_sees_the_steps_tools_as_the_step_hooks_left_them() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    let look = Tool::new("look", "Lists the step's tools.").run_json(
        json!({"type": "object"}),
        move |_, cx: ToolCx| {
            let names: Vec<String> = cx.tools().iter().map(|t| t.name().to_string()).collect();
            s2.lock().unwrap().push(names);
            async { Ok("seen") }
        },
    );
    let agent = Agent::new("x")
        .tool(look)
        .tool(echo("hidden").with_deferred(true))
        .tool(echo("dropped"))
        .on(|e: hook::Step, _| async move {
            let mut e = e.without_tool("dropped");
            e.tools.push(echo("added"));
            e
        });
    let p = ScriptedProvider::new().call("look", json!({})).text("ok");
    let s = runtime(&p, mem()).session(&agent, SessionId::new());
    s.prompt("go").await.unwrap().wait().await.unwrap();
    assert_eq!(*seen.lock().unwrap(), [vec!["look", "hidden", "added"]]);
    assert!(ToolCx::detached("c").tools().is_empty());
}

#[tokio::test]
async fn an_image_a_tool_returned_is_kept_and_goes_to_models_that_read_images() {
    let image = Media::base64("image/png", "iVBO");
    let returned = image.clone();
    let agent = Agent::new("x").tool(Tool::new("shot", "Takes a screenshot.").run(
        move |_: Empty, _| {
            let image = returned.clone();
            async move { Ok::<_, ToolError>(ToolResult::ok("shot.png").with_media(image)) }
        },
    ));
    // Nobody said of "listed" or "unknown" whether they read images.
    let models = [
        ("eyes", true),
        ("blind", false),
        ("listed", true),
        ("unknown", true),
    ];
    for (model, seen) in models {
        let p = ScriptedProvider::new()
            .call("shot", json!({}))
            .text("done")
            .model(ModelInfo::new("eyes").images(true))
            .model(ModelInfo::new("blind").images(false))
            .model(ModelInfo::new("listed"));
        let store = mem();
        let rt = Runtime::builder()
            .provider(p.clone())
            .store(store)
            .model(model)
            .build();
        let s = rt.session(&agent, SessionId::new());
        s.prompt("look").await.unwrap().wait().await.unwrap();
        let requests = p.requests();
        let sent = &requests[1].messages.last().unwrap().content[0];
        let Content::ToolResult { output, media, .. } = sent else {
            panic!("{sent:?}")
        };
        assert_eq!(media.as_slice() == [image.clone()], seen, "{model}");
        assert_eq!(
            output.contains("image left out"),
            !seen,
            "{model}: {output}"
        );
        let kept = s.history().await.unwrap();
        assert!(
            kept.iter().flat_map(|m| &m.content).any(|c| matches!(
                c,
                Content::ToolResult { output, media, .. } if output == "shot.png" && *media == [image.clone()]
            )),
            "{model}: the session keeps it"
        );
    }
}

#[tokio::test]
async fn an_image_comes_back_when_the_session_returns_to_a_model_that_reads_images() {
    let image = Media::base64("image/png", "iVBO");
    let returned = image.clone();
    let agent = Agent::new("x").tool(Tool::new("shot", "Takes a screenshot.").run(
        move |_: Empty, _| {
            let image = returned.clone();
            async move { Ok::<_, ToolError>(ToolResult::ok("shot.png").with_media(image)) }
        },
    ));
    let p = ScriptedProvider::new()
        .call("shot", json!({}))
        .text("one")
        .text("two")
        .text("three")
        .model(ModelInfo::new("eyes").images(true))
        .model(ModelInfo::new("blind").images(false));
    let rt = Runtime::builder()
        .provider(p.clone())
        .store(mem())
        .model("eyes")
        .build();
    let s = rt.session(&agent, SessionId::new());
    s.prompt("look").await.unwrap().wait().await.unwrap();
    for model in ["blind", "eyes"] {
        s.set_model(model).await.unwrap();
        s.prompt("again").await.unwrap().wait().await.unwrap();
    }
    let seen: Vec<bool> = p.requests()[1..]
        .iter()
        .map(|r| {
            let mut blocks = r.messages.iter().flat_map(|m| &m.content);
            blocks.any(
                |c| matches!(c, Content::ToolResult { media, .. } if *media == [image.clone()]),
            )
        })
        .collect();
    assert_eq!(seen, [true, false, true]);
}

#[derive(Deserialize, JsonSchema)]
struct Empty {}
