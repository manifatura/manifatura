//! `Decided`: what the policy concluded, reported for every way it decides.

use std::sync::{Arc, Mutex};

use manifatura_actions::{Action, Actions, Answer, ApprovalEvent, Approvals};
use manifatura_core::{Agent, Hooks, Record, Runtime, Session, SessionId, Tool};
use manifatura_policy::{Context, Decided, Effect, Policy, Rules};
use manifatura_testing::ScriptedProvider;
use serde_json::{Value, json};

type Seen = Arc<Mutex<Vec<Decided>>>;

fn policy() -> Policy {
    let user: Rules = serde_json::from_value(json!({
        "allow": ["exec_command(git)"],
        "ask": ["exec_command(git push)"],
        "deny": ["exec_command(rm)"]
    }))
    .unwrap();
    let project: Rules =
        serde_json::from_value(json!({ "allow": ["exec_command(cargo test)"] })).unwrap();
    Policy::new()
        .rules("user", &user)
        .unwrap()
        .rules("project", &project)
        .unwrap()
        .guard("it is dangerous", |a, _| {
            a.input["cmd"]
                .as_str()
                .is_some_and(|c| c.contains("danger"))
        })
}

fn seeing() -> (Seen, Hooks) {
    let seen = Seen::default();
    let s = seen.clone();
    let hooks = Hooks::new().on(move |d: Decided, _cx| {
        s.lock().unwrap().push(d);
        async {}
    });
    (seen, hooks)
}

fn session(hooks: Hooks, approvals: &Approvals, lines: &[&str]) -> Session {
    let mut p = ScriptedProvider::new();
    for line in lines {
        p = p.call("exec_command", json!({ "cmd": line }));
    }
    let rt = Runtime::builder()
        .provider(p.text("done"))
        .model("m")
        .runner(Actions::new().approvals(approvals))
        .build();
    let exec = Tool::new("exec_command", "Runs a command.")
        .run_json(json!({"type": "object"}), |_, _| async { Ok("ran") });
    rt.session(
        &Agent::new("t").tool(exec).hooks(hooks),
        SessionId::from("s"),
    )
}

/// The effect, the deciding rule's source, the guard and `always` of a decision.
fn why(d: &Decided) -> (Effect, Option<&str>, Option<&str>, bool) {
    let source = d.verdict.rule.as_ref().and_then(|e| e.source.as_deref());
    (
        d.verdict.effect,
        source,
        d.verdict.guard.as_deref(),
        d.always,
    )
}

async fn records(session: &Session, of: &str) -> Vec<Value> {
    session
        .entries()
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.record {
            Record::Custom { kind, data } if kind == of => Some(data),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn each_way_to_decide_is_reported_once_with_its_reason() {
    let approvals = Approvals::new();
    let (a, mut events) = (approvals.clone(), approvals.subscribe());
    tokio::spawn(async move {
        while let Ok(e) = events.recv().await {
            if let ApprovalEvent::Requested(r) = e {
                a.answer(&r.id, Answer::AllowAlways);
            }
        }
    });
    let (seen, observer) = seeing();
    let policy = policy();
    let s = session(
        policy.hooks().and(observer),
        &approvals,
        &[
            "rm x",
            "git status",
            "git push",
            "git push",
            "danger",
            "make",
        ],
    );
    s.prompt("go").await.unwrap().wait().await.unwrap();
    let seen = seen.lock().unwrap();
    let all: Vec<_> = seen.iter().map(why).collect();
    assert_eq!(
        all,
        [
            (Effect::Deny, Some("user"), None, false),
            (Effect::Allow, Some("user"), None, false),
            (Effect::Ask, Some("user"), None, false),
            // "Always", given just before, covers it.
            (Effect::Ask, Some("user"), None, true),
            (Effect::Ask, None, Some("it is dangerous"), false),
            // No rule, no guard: the default.
            (Effect::Ask, None, None, false),
        ]
    );
    assert!(seen.iter().all(|d| d.action.is_call()));
}

#[test]
fn a_verdict_names_the_rule_for_each_resource() {
    let id = SessionId::from("s");
    let of = |line: &str| {
        let v = policy().decide(
            &Action::new("exec_command", json!({ "cmd": line })),
            Context::new(&id),
        );
        let resources: Vec<_> = v
            .resources
            .into_iter()
            .map(|(r, e)| (r, e.map(|e| (e.effect, e.source.unwrap()))))
            .collect();
        (v.effect, resources)
    };
    let user = |effect| Some((effect, "user".to_string()));
    assert_eq!(
        of("git status && cargo test"),
        (
            Effect::Allow,
            vec![
                ("git status".into(), user(Effect::Allow)),
                ("cargo test".into(), Some((Effect::Allow, "project".into()))),
            ]
        )
    );
    // The strictest rule for each; the unnamed one is why the rest isn't allowed.
    assert_eq!(
        of("git push && make && rm x"),
        (
            Effect::Deny,
            vec![
                ("git push".into(), user(Effect::Ask)),
                ("make".into(), None),
                ("rm x".into(), user(Effect::Deny)),
            ]
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_is_reported_before_it_is_answered() {
    let approvals = Approvals::new();
    let mut events = approvals.subscribe();
    let (seen, observer) = seeing();
    let s = session(policy().hooks().and(observer), &approvals, &["git push"]);
    let turn = s.prompt("go").await.unwrap();
    assert!(matches!(
        events.recv().await.unwrap(),
        ApprovalEvent::Requested(_)
    ));
    assert_eq!(seen.lock().unwrap().len(), 1, "while it waits");
    turn.abort();
    let _ = turn.wait().await;
    assert_eq!(
        why(&seen.lock().unwrap()[0]),
        (Effect::Ask, Some("user"), None, false)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn picked_decisions_are_recorded_with_their_rules_and_without_the_input() {
    let policy = policy();
    let s = session(
        policy
            .hooks()
            .and(policy.record_decisions(|d| d.verdict.effect == Effect::Allow)),
        &Approvals::new(),
        &["rm x", "git status && cargo test"],
    );
    s.prompt("go").await.unwrap().wait().await.unwrap();
    let mut kept = records(&s, "policy").await;
    assert_eq!(kept.len(), 1, "{kept:?}");
    let call = kept[0].as_object_mut().unwrap().remove("call_id");
    assert!(call.is_some_and(|id| id.is_string()));
    let git = json!({ "rule": "exec_command(git)", "effect": "allow", "source": "user" });
    let cargo =
        json!({ "rule": "exec_command(cargo test)", "effect": "allow", "source": "project" });
    assert_eq!(
        kept[0],
        json!({
            "action": "exec_command",
            "effect": "allow",
            "rule": cargo,
            "resources": [
                { "resource": "git status", "rule": git },
                { "resource": "cargo test", "rule": cargo },
            ],
        })
    );
}
