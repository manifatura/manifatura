use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use manifatura_core::hook::InputKind;
use manifatura_core::*;
use manifatura_testing::ScriptedProvider;
use serde_json::{Value, json};
use tokio::sync::broadcast;

fn runtime(p: &ScriptedProvider) -> Runtime {
    Runtime::builder()
        .provider(p.clone())
        .store(Arc::new(MemoryStore::new()))
        .build()
}

fn drain(rx: &mut broadcast::Receiver<Event>) -> Vec<Event> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

fn diff() -> Tool {
    Tool::new("diff", "Diffs.").run_json(json!({"type":"object"}), |_, cx: ToolCx| async move {
        cx.custom("diff", json!({ "hunks": 1 }));
        Ok("changed")
    })
}

type Watches = Arc<Mutex<Vec<(InFlight, broadcast::Receiver<Event>)>>>;

/// Watches the session before every event it sends, including between recording something and
/// telling of it, and checks each watch against what the session recorded in the end: every
/// entry after its leaf is told once (or is a running tool's, already in `InFlight`), and none
/// up to it is told again.
#[tokio::test]
async fn watching_before_any_event_misses_and_repeats_nothing() {
    let session: Arc<OnceLock<Session>> = Arc::default();
    let watches: Watches = Arc::default();
    let (s2, w2) = (session.clone(), watches.clone());
    let retried = Arc::new(Mutex::new(false));
    let agent = Agent::new("x")
        .tool(diff())
        .on(|e: hook::ToolResult, cx| async move {
            cx.custom("audit", json!({ "tool": e.call.name }));
            cx.note("a note");
            cx.steer("from a hook");
            e
        })
        .on(move |_: hook::ModelError, _cx| {
            let r = retried.clone();
            async move {
                let mut r = r.lock().unwrap();
                let again = !*r;
                *r = true;
                if again {
                    hook::Recover::Retry
                } else {
                    hook::Recover::Fail
                }
            }
        })
        .on(move |e: Event, _cx| {
            let (s, w) = (s2.clone(), w2.clone());
            async move {
                w.lock().unwrap().push(s.get().unwrap().watch());
                if matches!(e, Event::ActionStarted { .. }) {
                    s.get().unwrap().steer("from a person").unwrap();
                }
            }
        });
    let p = ScriptedProvider::new()
        .call("diff", json!({}))
        .breaks_after("half a", "broke")
        .text("ok");
    let rt = runtime(&p);
    let s = session.get_or_init(|| rt.session(&agent, SessionId::new()));
    let (before, rx) = s.watch();
    watches.lock().unwrap().push((before, rx));
    let reply = s
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(reply.text, "ok");

    let path = s.path().await.unwrap();
    let told = |r: &Record| {
        matches!(
            r,
            Record::Message { .. } | Record::Custom { .. } | Record::Compaction { .. }
        )
    };
    let mut watches = std::mem::take(&mut *watches.lock().unwrap());
    assert!(watches.len() > 15, "{}", watches.len());
    for (i, (in_flight, rx)) in watches.iter_mut().enumerate() {
        let after = drain(rx);
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for e in &after {
            if let Some(entry) = e.entry() {
                *counts.entry(entry).or_default() += 1;
            }
        }
        // A running tool's custom records, told before they are stored.
        let pending: Vec<&str> = in_flight
            .turn
            .iter()
            .flat_map(|t| &t.calls)
            .flat_map(|c| &c.custom)
            .map(|c| c.entry.as_str())
            .collect();
        let at = in_flight
            .leaf
            .as_ref()
            .map(|l| path.iter().position(|e| e.id == *l).unwrap() + 1)
            .unwrap_or(0);
        for e in &path[..at] {
            assert_eq!(
                counts.get(e.id.as_str()),
                None,
                "watch {i}: {e:?} told again"
            );
        }
        for e in path[at..].iter().filter(|e| told(&e.record)) {
            let n = counts.get(e.id.as_str()).copied().unwrap_or(0)
                + pending.iter().filter(|p| **p == e.id).count();
            assert_eq!(n, 1, "watch {i}: {e:?} told {n} times");
        }
        // The reply being written, from where the watch found it.
        let mut text = in_flight
            .turn
            .as_ref()
            .map(|t| t.text.clone())
            .unwrap_or_default();
        for e in &after {
            match e {
                Event::TextDelta { text: t, .. } => text.push_str(t),
                Event::StepStarted { .. } | Event::MessageDropped { .. } => text.clear(),
                Event::MessageAppended { message, .. } if message.role == Role::Assistant => {
                    assert_eq!(text, message.text(), "watch {i}");
                    text.clear();
                }
                _ => {}
            }
        }
    }
}

#[tokio::test]
async fn watch_gives_the_reply_being_written_and_the_queue() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let g = gate.clone();
    let wait = Tool::new("wait", "waits").run_json(json!({"type":"object"}), move |_, _| {
        let g = g.clone();
        async move {
            g.notified().await;
            Ok("waited")
        }
    });
    let agent = Agent::new("x").tool(wait);
    let p = ScriptedProvider::new().call("wait", json!({})).text("done");
    let rt = runtime(&p);
    let s = rt.session(&agent, SessionId::new());
    let mut turn = s.prompt("go").await.unwrap();
    while let Some(e) = turn.next_event().await {
        if matches!(e, Event::ActionStarted { .. }) {
            break;
        }
    }
    let steered = s.steer("and this").unwrap();
    let next = s.prompt("later").await.unwrap();
    let (now, mut rx) = s.watch();
    let t = now.turn.as_ref().unwrap();
    assert_eq!(t.id, turn.id());
    assert_eq!(t.step, 1);
    assert_eq!(t.calls.len(), 1);
    assert_eq!(t.calls[0].name, "wait");
    assert!(t.calls[0].result.is_none());
    let queued: Vec<(&str, InputKind, &str)> = now
        .queued
        .iter()
        .map(|q| (q.id.as_str(), q.kind, q.text.as_str()))
        .collect();
    assert_eq!(
        queued,
        [
            (steered.input.as_str(), InputKind::Steer, "and this"),
            (next.id(), InputKind::Prompt, "later"),
        ]
    );
    gate.notify_one();
    assert_eq!(
        turn.wait().await.unwrap().into_reply().unwrap().text,
        "done"
    );
    let events = drain(&mut rx);
    assert!(events.iter().any(|e| matches!(
        e,
        Event::InputPlaced { id, kind: InputKind::Steer, .. } if *id == steered.input
    )));
    // The second turn's prompt, at the end of the script, fails; it was still placed.
    let _ = next.wait().await;
    let (now, _) = s.watch();
    assert!(now.turn.is_none());
    assert!(now.queued.is_empty());
}

#[tokio::test]
async fn a_dropped_input_and_a_failed_call_are_told() {
    let agent =
        Agent::new("x").on(|e: hook::Input, _cx| async move { (e.text != "drop me").then_some(e) });
    let p = ScriptedProvider::new().breaks_after("half a", "broke");
    let rt = runtime(&p);
    let s = rt.session(&agent, SessionId::new());
    let (_, mut rx) = s.watch();
    let dropped = s.prompt("drop me").await.unwrap();
    let id = dropped.id().to_string();
    dropped.wait().await.unwrap();
    s.prompt("go").await.unwrap().wait().await.unwrap_err();
    let kinds: Vec<String> = drain(&mut rx)
        .iter()
        .map(|e| {
            serde_json::to_value(e).unwrap()["type"]
                .as_str()
                .unwrap()
                .into()
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "input.queued",
            "turn.started",
            "input.dropped",
            "turn.completed",
            "input.queued",
            "turn.started",
            "input.placed",
            "step.started",
            "text.delta",
            "message.dropped",
            "turn.completed",
        ]
    );
    let (now, _) = s.watch();
    assert!(now.queued.iter().all(|q| q.id != id));
}

#[tokio::test]
async fn settings_branches_notes_and_custom_records_are_told() {
    let p = ScriptedProvider::new().text("hi");
    let rt = runtime(&p);
    let s = rt.session(&Agent::new("x"), SessionId::new());
    s.prompt("go").await.unwrap().wait().await.unwrap();
    let first = s.path().await.unwrap()[0].id.clone();
    let (now, mut rx) = s.watch();
    assert_eq!(
        now.leaf,
        s.path().await.unwrap().last().map(|e| e.id.clone())
    );
    s.set_label("named").await.unwrap();
    s.note("a note").await.unwrap();
    s.append_custom("mark", json!(1)).await.unwrap();
    s.branch(Some(first.clone())).await.unwrap();
    let events = drain(&mut rx);
    assert!(
        matches!(&events[0], Event::StatusChanged { status } if status.label.as_deref() == Some("named"))
    );
    assert!(matches!(&events[1], Event::MessageAppended { turn, .. } if turn.is_empty()));
    assert!(matches!(&events[2], Event::Custom { kind, call_id: None, .. } if kind == "mark"));
    assert!(matches!(&events[3], Event::BranchChanged { leaf } if *leaf == Some(first.clone())));
    assert_eq!(events.len(), 4);
    assert_eq!(s.watch().0.leaf, Some(first));
    assert_eq!(s.watch().0.status.label.as_deref(), Some("named"));
}

#[tokio::test]
async fn a_session_that_closes_says_so() {
    let agent = Agent::new("x").on(|_: hook::SessionStart, _cx| async move {
        panic!("start hook broke");
    });
    let p = ScriptedProvider::new().text("hi");
    let rt = runtime(&p);
    let s = rt.session(&agent, SessionId::new());
    let (_, mut rx) = s.watch();
    let turn = s.prompt("go").await.unwrap();
    let id = turn.id().to_string();
    assert!(matches!(turn.wait().await, Err(Error::Closed(Some(_)))));
    let events = drain(&mut rx);
    assert!(matches!(&events[1], Event::InputDropped { id: d, .. } if *d == id));
    let Event::SessionClosed { reason } = &events[2] else {
        panic!("{events:?}")
    };
    assert_eq!(reason.message, "start hook broke");
    let (now, _) = s.watch();
    assert_eq!(now.closed.as_ref(), Some(reason));
    assert!(now.queued.is_empty());
    let _: Value = serde_json::to_value(&events[2]).unwrap();
}
