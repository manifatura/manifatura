//! Sessions started by other sessions: from a tool, a hook or the app.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use manifatura_core::*;
use manifatura_testing::ScriptedProvider;
use serde_json::json;

/// Routes each request by the agent's instructions: "child" to `child`, "slow" to a model that
/// answers only once aborted, anything else to `main`.
#[derive(Clone, Default)]
struct Routed {
    main: ScriptedProvider,
    child: ScriptedProvider,
}

impl Provider for Routed {
    fn stream(&self, req: ModelRequest, abort: Abort) -> BoxStream<'static, StreamEvent> {
        match req.system.as_str() {
            "child" => self.child.stream(req, abort),
            "slow" => futures_util::stream::once(async move {
                abort.aborted().await;
                StreamEvent::Done(Response {
                    message: Message::new(Role::Assistant, Vec::new()),
                    stop: StopReason::Aborted,
                    usage: Usage::default(),
                })
            })
            .boxed(),
            _ => self.main.stream(req, abort),
        }
    }

    fn default_model(&self) -> Option<String> {
        Some("scripted".into())
    }
}

fn runtime(p: &Routed, store: Arc<dyn Store>) -> Runtime {
    Runtime::builder().provider(p.clone()).store(store).build()
}

/// A tool that hands its input to a child running `agent` and returns the child's reply.
fn delegate(agent: Agent) -> Tool {
    Tool::new("delegate", "Hands a task to a helper.").run_json(
        json!({"type": "object"}),
        move |input, cx: ToolCx| {
            let agent = agent.clone();
            async move {
                let child = cx.child(
                    &agent,
                    SessionId::from(format!("{}.helper-{}", cx.session_id(), cx.call_id())),
                );
                let reply = child
                    .prompt(input["task"].as_str().unwrap_or_default())
                    .await?
                    .wait()
                    .await?
                    .into_reply()
                    .expect("reply");
                Ok(format!("{}: {}", child.id().as_str(), reply.text))
            }
        },
    )
}

#[tokio::test]
async fn a_tool_starts_a_child_that_records_where_it_comes_from() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let p = Routed {
        main: ScriptedProvider::new()
            .call("delegate", json!({"task": "look"}))
            .text("done"),
        child: ScriptedProvider::new().text("found it"),
    };
    let rt = runtime(&p, store.clone());
    let parent = rt.session(
        &Agent::new("main").tool(delegate(Agent::new("child").name("helper"))),
        SessionId::from("top"),
    );
    let turn = parent.prompt("go").await.unwrap();
    let turn_id = turn.id().to_owned();
    turn.wait().await.unwrap();

    let sessions = store.list().await.unwrap();
    let child = sessions
        .iter()
        .find(|m| m.lineage.is_some())
        .expect("a child session");
    assert!(child.id.as_str().starts_with("top.helper-"));
    assert_eq!(child.agent.as_deref(), Some("helper"));
    let lineage = child.lineage.as_ref().unwrap();
    assert_eq!(lineage.parent.as_str(), "top");
    assert_eq!(lineage.root.as_str(), "top");
    assert_eq!(lineage.depth, 1);
    assert!(matches!(&lineage.origin, Origin::Tool { call } if !call.is_empty()));
    assert_eq!(lineage.turn.as_deref(), Some(turn_id.as_str()));
    assert_eq!(parent.lineage().await.unwrap(), None);

    // The lineage is in the child's header: it survives reopening.
    let reopened =
        runtime(&Routed::default(), store.clone()).session(&Agent::new("child"), child.id.clone());
    assert_eq!(reopened.lineage().await.unwrap().as_ref(), Some(lineage));
    assert_eq!(
        texts(&reopened.history().await.unwrap()),
        ["look", "found it"]
    );
}

#[tokio::test]
async fn the_app_starts_children_and_lineage_follows_the_tree() {
    let p = Routed {
        child: ScriptedProvider::new().text("one").text("two"),
        ..Routed::default()
    };
    let rt = runtime(&p, Arc::new(MemoryStore::new()));
    let top = rt.session(&Agent::new("main"), SessionId::from("top"));
    let child = top
        .child(
            &Agent::new("child").name("a b/c"),
            SessionId::from("top.child-1"),
        )
        .await
        .unwrap();
    assert_eq!(child.id().as_str(), "top.child-1");
    child.prompt("hi").await.unwrap().wait().await.unwrap();
    let lineage = child.lineage().await.unwrap().unwrap();
    assert_eq!(lineage.origin, Origin::App);
    assert_eq!(lineage.turn, None);

    let grandchild = child
        .child(
            &Agent::new("child"),
            SessionId::from("top.child-1.grandchild"),
        )
        .await
        .unwrap();
    grandchild.prompt("hi").await.unwrap().wait().await.unwrap();
    let lineage = grandchild.lineage().await.unwrap().unwrap();
    assert_eq!(&lineage.parent, child.id());
    assert_eq!(lineage.root.as_str(), "top");
    assert_eq!(lineage.depth, 2);
}

#[tokio::test]
async fn a_hook_starts_a_child_and_stops_at_a_depth() {
    // A reviewer that runs at the end of every top-level turn and asks for a fix when it finds
    // something. The reviewer runs the same hook: lineage keeps it from starting its own.
    let seen: Arc<Mutex<Vec<Lineage>>> = Arc::default();
    let reviewer = {
        let seen = seen.clone();
        Hooks::new().on(move |e: hook::TurnEnd, cx: HookCx| {
            let seen = seen.clone();
            async move {
                if cx.lineage().is_some() {
                    return hook::Next::Done;
                }
                let child = cx.child(&Agent::new("child").name("reviewer"), SessionId::new());
                let review = child
                    .prompt(e.message.text())
                    .await
                    .unwrap()
                    .wait()
                    .await
                    .unwrap()
                    .into_reply()
                    .unwrap();
                let lineage = child.lineage().await.unwrap().unwrap();
                seen.lock().unwrap().push(lineage);
                if review.text == "none" {
                    hook::Next::Done
                } else {
                    hook::Next::Continue(review.text)
                }
            }
        })
    };
    let p = Routed {
        main: ScriptedProvider::new().text("draft").text("fixed"),
        child: ScriptedProvider::new().text("fix the typo").text("none"),
    };
    let rt = runtime(&p, Arc::new(MemoryStore::new()));
    let s = rt.session(&Agent::new("main").hooks(reviewer), SessionId::new());
    let reply = s
        .prompt("write")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(reply.text, "fixed");

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(
        seen.iter()
            .all(|l| l.origin == Origin::Hook && l.depth == 1 && l.turn.is_some())
    );
    assert_eq!(
        texts(&p.main.requests()[1].messages),
        ["write", "draft", "fix the typo"]
    );
}

#[tokio::test]
async fn aborting_the_parent_turn_aborts_the_child() {
    let result: Arc<Mutex<Option<String>>> = Arc::default();
    let tool = {
        let result = result.clone();
        Tool::new("delegate", "Hands a task to a helper.").run_json(
            json!({"type": "object"}),
            move |_, cx: ToolCx| {
                let result = result.clone();
                async move {
                    let child = cx.child(&Agent::new("slow"), SessionId::new());
                    let r = child.prompt("wait").await.unwrap().wait().await;
                    *result.lock().unwrap() = Some(format!("{r:?}"));
                    Ok("stopped")
                }
            },
        )
    };
    let p = Routed {
        main: ScriptedProvider::new().call("delegate", json!({})),
        ..Routed::default()
    };
    let rt = runtime(&p, Arc::new(MemoryStore::new()));
    let s = rt.session(&Agent::new("main").tool(tool), SessionId::new());
    let turn = s.prompt("go").await.unwrap();
    let abort = turn.abort_handle();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        abort.abort();
    });
    let outcome = tokio::time::timeout(Duration::from_secs(5), turn.wait())
        .await
        .expect("the parent turn ends");
    assert!(matches!(outcome, Err(Error::Aborted)), "{outcome:?}");
    let child = result.lock().unwrap().clone().expect("the child ended");
    assert!(child.contains("Aborted"), "{child}");
}

fn texts(messages: &[Message]) -> Vec<String> {
    messages.iter().map(Message::text).collect()
}
