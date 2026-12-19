use manifatura_actions::{
    Action, Actions, Answer, ApprovalEvent, Approvals, MemoryJournal, Request,
};
use manifatura_core::{Abort, SessionId, ToolCall};
use serde_json::json;

fn request() -> Request {
    Request::new(
        SessionId::from("s"),
        ToolCall {
            id: "c1".into(),
            name: "exec_command".into(),
            input: json!({"cmd": "make"}),
        },
    )
    .reason("why")
}

#[tokio::test]
async fn a_request_waits_until_any_client_answers_it() {
    let approvals = Approvals::new();
    let mut events = approvals.subscribe();
    let asking = {
        let a = approvals.clone();
        tokio::spawn(async move { a.ask(request(), &Abort::new()).await })
    };
    let ApprovalEvent::Requested(r) = events.recv().await.unwrap() else {
        panic!("expected a request")
    };
    assert_eq!(r.reason.as_deref(), Some("why"));
    assert_eq!(r.scope, "exec_command {\"cmd\":\"make\"}");
    assert_eq!(approvals.pending(), vec![r.clone()]);

    assert!(approvals.answer(&r.id, Answer::AllowAlways));
    assert!(
        !approvals.answer(&r.id, Answer::Deny(None)),
        "the first answer wins"
    );
    assert_eq!(asking.await.unwrap(), Answer::AllowAlways);
    assert!(matches!(
        events.recv().await.unwrap(),
        ApprovalEvent::Answered {
            answer: Answer::AllowAlways,
            ..
        }
    ));
    assert!(approvals.pending().is_empty());
}

#[tokio::test]
async fn an_abort_cancels_the_request_and_denies() {
    let approvals = Approvals::new();
    let mut events = approvals.subscribe();
    let abort = Abort::new();
    let asking = {
        let (a, abort) = (approvals.clone(), abort.clone());
        tokio::spawn(async move { a.ask(request(), &abort).await })
    };
    let ApprovalEvent::Requested(r) = events.recv().await.unwrap() else {
        panic!("expected a request")
    };
    abort.abort();
    assert!(matches!(asking.await.unwrap(), Answer::Deny(Some(_))));
    assert!(
        matches!(events.recv().await.unwrap(), ApprovalEvent::Cancelled { id, .. } if id == r.id)
    );
    assert!(!approvals.answer(&r.id, Answer::Allow));
}

#[tokio::test]
async fn an_action_that_is_not_a_tool_call_is_asked_about_the_same_way() {
    let approvals = Approvals::new();
    let mut events = approvals.subscribe();
    let action = Action::new("connect", json!({"host": "docs.rs", "port": 443}))
        .summary("connect to docs.rs:443")
        .grant(["docs.rs"]);
    let asking = {
        let a = approvals.clone();
        let action = action.clone();
        tokio::spawn(async move {
            a.ask(Request::new(SessionId::from("s"), action), &Abort::new())
                .await
        })
    };
    let ApprovalEvent::Requested(r) = events.recv().await.unwrap() else {
        panic!("expected a request")
    };
    assert_eq!(r.action, action);
    assert!(!r.action.is_call());
    assert_eq!(r.scope, "connect {\"host\":\"docs.rs\",\"port\":443}");
    approvals.answer(&r.id, Answer::Allow);
    assert_eq!(asking.await.unwrap(), Answer::Allow);
    // A client reads it as it was sent, the call id and empty fields left out.
    let sent = serde_json::to_value(&r.action).unwrap();
    assert_eq!(
        sent,
        json!({"name": "connect", "input": {"host": "docs.rs", "port": 443},
               "summary": "connect to docs.rs:443", "grants": ["docs.rs"]})
    );
}

#[test]
fn a_tool_call_is_an_action_named_by_its_tool() {
    let call = ToolCall {
        id: "c1".into(),
        name: "exec_command".into(),
        input: json!({"cmd": "make"}),
    };
    let action = Action::from(&call);
    assert_eq!(action.name, "exec_command");
    assert_eq!(action.call_id.as_deref(), Some("c1"));
    assert!(action.is_call() && action.grants.is_empty());
}

fn ask_in(approvals: &Approvals, session: &str) -> tokio::task::JoinHandle<Answer> {
    let (a, r) = (
        approvals.clone(),
        Request::new(SessionId::from(session), request().action),
    );
    tokio::spawn(async move { a.ask(r, &Abort::new()).await })
}

/// Waits until `n` requests are pending.
async fn until_pending(approvals: &Approvals, n: usize) {
    while approvals.pending().len() < n {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn watch_gives_the_requests_in_the_order_asked_and_what_follows() {
    let approvals = Approvals::new();
    let mut asks = Vec::new();
    for s in ["a", "b", "c", "d", "e"] {
        asks.push(ask_in(&approvals, s));
        until_pending(&approvals, asks.len()).await;
    }
    let (now, mut events) = approvals.watch();
    let sessions: Vec<&str> = now.iter().map(|r| r.session.as_str()).collect();
    assert_eq!(sessions, ["a", "b", "c", "d", "e"]);
    assert!(now.iter().all(|r| r.asked_ms > 0 && r.root == r.session));
    assert!(approvals.answer(&now[2].id, Answer::Allow));
    let ApprovalEvent::Answered { id, .. } = events.recv().await.unwrap() else {
        panic!("expected an answer")
    };
    assert_eq!(id, now[2].id);
    assert!(events.try_recv().is_err(), "nothing from before the watch");
    for a in asks {
        a.abort();
    }
}

#[tokio::test]
async fn a_request_whose_asker_goes_away_is_cancelled() {
    let approvals = Approvals::new();
    let asking = ask_in(&approvals, "s");
    until_pending(&approvals, 1).await;
    let (now, mut events) = approvals.watch();
    asking.abort();
    let _ = asking.await;
    assert!(matches!(
        events.recv().await.unwrap(),
        ApprovalEvent::Cancelled { id, .. } if id == now[0].id
    ));
    assert!(approvals.pending().is_empty());
    assert!(!approvals.answer(&now[0].id, Answer::Allow));
}

#[tokio::test]
async fn a_subagents_request_names_its_root() {
    use manifatura_core::{Agent, Runtime};
    use manifatura_testing::ScriptedProvider;

    let approvals = Approvals::new();
    let p = ScriptedProvider::new()
        .call("exec_command", json!({}))
        .text("done");
    let rt = Runtime::builder()
        .provider(p)
        .runner(Actions::new(MemoryJournal::new()))
        .build();
    let parent = rt.session(&Agent::new("x"), SessionId::from("root"));
    let tool = manifatura_core::Tool::new("exec_command", "runs")
        .run_json(json!({"type":"object"}), |_, _| async { Ok("ran") });
    let agent = Agent::new("child")
        .name("child")
        .tool(tool)
        .hooks(approvals.ask_by(|_| true, manifatura_actions::call_scope));
    let child = parent.child(&agent, SessionId::new()).await.unwrap();
    let (_, mut events) = approvals.watch();
    let turn = child.prompt("go").await.unwrap();
    let ApprovalEvent::Requested(r) = events.recv().await.unwrap() else {
        panic!("expected a request")
    };
    assert_eq!(&r.session, child.id());
    assert_eq!(r.root.as_str(), "root");
    approvals.answer(&r.id, Answer::Allow);
    turn.wait().await.unwrap();
}
