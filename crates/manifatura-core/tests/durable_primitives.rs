use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use manifatura_core::*;
use manifatura_testing::ScriptedProvider;
use serde_json::{Value, json};

fn runtime(p: &ScriptedProvider, store: Arc<dyn Store>) -> Runtime {
    Runtime::builder()
        .provider(p.clone())
        .store(store)
        .model("m")
        .build()
}

fn mem() -> Arc<dyn Store> {
    Arc::new(MemoryStore::new())
}

fn counting_tool(name: &str, count: Arc<AtomicUsize>, out: &str) -> Tool {
    let out = out.to_string();
    Tool::new(name, "test tool").run_json(json!({"type": "object"}), move |_, _| {
        count.fetch_add(1, Ordering::SeqCst);
        let out = out.clone();
        async move { Ok(out) }
    })
}

#[tokio::test]
async fn resume_handles_empty_finished_and_user_leaves() {
    let store = mem();
    let id = SessionId::from("s-resume");

    // 1. Empty session: no provider call, empty reply.
    let p = ScriptedProvider::new();
    let rt = runtime(&p, store.clone());
    let s = rt.session(&Agent::new("x"), id.clone());
    let outcome = s.resume().await.unwrap().wait().await.unwrap();
    let reply = outcome.into_reply().expect("replied");
    assert!(reply.message.is_none());
    assert!(p.requests().is_empty());

    // 2. Seed a dangling user message (as if the process crashed mid-stream before assistant write).
    let user_entry = Entry::new(
        None,
        Record::Message {
            message: Message::user("hello before crash"),
        },
    );
    let header = Entry::new(
        None,
        Record::Header {
            v: RECORD_VERSION,
            agent: "x".into(),
            lineage: None,
        },
    );
    store.append(&id, &[header, user_entry]).await.unwrap();

    let p = ScriptedProvider::new().text("recovered reply");
    let rt = runtime(&p, store.clone());
    let s = rt.session(&Agent::new("x"), id.clone());
    let snap = s.inspect().await.unwrap();
    assert_eq!(snap.last_role, Some(Role::User));
    assert!(snap.unanswered_calls.is_empty());
    assert_eq!(snap.entry_count, 2);

    let reply = s
        .resume()
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(reply.text, "recovered reply");
    assert_eq!(p.requests().len(), 1);
    assert_eq!(p.requests()[0].messages.len(), 1);
    assert_eq!(p.requests()[0].messages[0].text(), "hello before crash");

    // 3. Already finished assistant reply: resume is an idempotent no-op with zero model calls.
    let p2 = ScriptedProvider::new();
    let rt2 = runtime(&p2, store.clone());
    let s2 = rt2.session(&Agent::new("x"), id);
    let reply2 = s2
        .resume()
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(reply2.text, "recovered reply");
    assert!(p2.requests().is_empty());
}

#[tokio::test]
async fn suspend_mid_batch_runs_planned_calls_and_resumes_cleanly_across_restarts() {
    let store = mem();
    let id = SessionId::from("s-suspend");

    let ran_a = Arc::new(AtomicUsize::new(0));
    let ran_b = Arc::new(AtomicUsize::new(0));
    let ran_c = Arc::new(AtomicUsize::new(0));
    let checkpointed: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let cp = checkpointed.clone();
    let approved = Arc::new(AtomicBool::new(false));
    let approved_flag = approved.clone();

    let build_agent = |ran_a: Arc<AtomicUsize>,
                       ran_b: Arc<AtomicUsize>,
                       ran_c: Arc<AtomicUsize>,
                       cp: Arc<Mutex<Vec<(String, String)>>>,
                       approved: Arc<AtomicBool>| {
        let cp_call = cp.clone();
        let cp_res = cp;
        Agent::new("x")
            .tool(counting_tool("a", ran_a, "res-a"))
            .tool(counting_tool("b", ran_b, "res-b"))
            .tool(counting_tool("c", ran_c, "res-c"))
            .on(|e: hook::UnfinishedCalls, _cx| async move {
                hook::UnfinishedDecision::Continue(e.tools)
            })
            .on(move |e: hook::ToolCall, _cx| {
                let cp_call = cp_call.clone();
                let approved = approved.clone();
                async move {
                    if let Some((_, out)) = cp_call
                        .lock()
                        .unwrap()
                        .iter()
                        .find(|(id, _)| *id == e.call.id)
                        .cloned()
                    {
                        return hook::ToolDecision::Result(ToolResult::ok(out));
                    }
                    if e.call.name == "b" && !approved.load(Ordering::SeqCst) {
                        return hook::ToolDecision::Suspend {
                            kind: "approval".into(),
                            data: json!({ "call_id": e.call.id }),
                        };
                    }
                    hook::ToolDecision::Run(e)
                }
            })
            .on(move |e: hook::ToolResult, _cx| {
                let cp_res = cp_res.clone();
                async move {
                    if let Ok(r) = &e.result {
                        cp_res
                            .lock()
                            .unwrap()
                            .push((e.call.id.clone(), r.output.clone()));
                    }
                    e
                }
            })
    };

    // First process: model calls [a, b, c]; a runs and checkpoints, b suspends, c never starts.
    let p1 = ScriptedProvider::new().calls(&[("a", json!({})), ("b", json!({})), ("c", json!({}))]);
    let rt1 = runtime(&p1, store.clone());
    let agent1 = build_agent(
        ran_a.clone(),
        ran_b.clone(),
        ran_c.clone(),
        cp.clone(),
        approved_flag.clone(),
    );
    let s1 = rt1.session(&agent1, id.clone());
    let mut turn1 = s1.prompt("go").await.unwrap();
    let mut completed_status = None;
    while let Some(ev) = turn1.next_event().await {
        if let Event::TurnCompleted { result, .. } = ev {
            completed_status = Some(result);
        }
    }
    let outcome1 = turn1.wait().await.unwrap();
    let susp = outcome1.into_suspended().expect("turn suspended");
    assert_eq!(susp.kind, "approval");
    assert_eq!(
        completed_status,
        Some(Ok(TurnStatus::Suspended {
            kind: "approval".into(),
            data: susp.data.clone(),
        }))
    );
    assert_eq!(ran_a.load(Ordering::SeqCst), 1);
    assert_eq!(ran_b.load(Ordering::SeqCst), 0);
    assert_eq!(ran_c.load(Ordering::SeqCst), 0);

    // No Role::Tool message was committed yet; all 3 calls remain unanswered.
    let snap = s1.inspect().await.unwrap();
    assert_eq!(snap.last_role, Some(Role::Assistant));
    assert_eq!(snap.unanswered_calls.len(), 3);

    // Simulate appending a custom record while suspended (e.g. an audit record):
    // `last_message_entry` stays pinned to the assistant message while `leaf` advances.
    let assistant_entry = snap.last_message_entry.clone().unwrap();
    s1.append_custom("audit", json!({"approved_by": "alice"}))
        .await
        .unwrap();
    let snap_after_custom = s1.inspect().await.unwrap();
    assert_ne!(snap_after_custom.leaf, snap.leaf);
    assert_eq!(
        snap_after_custom.last_message_entry.as_deref(),
        Some(assistant_entry.as_str())
    );
    drop(s1);
    drop(rt1);

    // Second process: approve b, reopen session in a brand-new Runtime, and resume.
    approved.store(true, Ordering::SeqCst);
    let p2 = ScriptedProvider::new().text("all three done");
    let rt2 = runtime(&p2, store.clone());
    let agent2 = build_agent(ran_a.clone(), ran_b.clone(), ran_c.clone(), cp, approved);
    let s2 = rt2.session(&agent2, id);
    let reply = s2
        .resume()
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .expect("replied");
    assert_eq!(reply.text, "all three done");
    // `a` was replayed from checkpoint (still 1); `b` and `c` ran once each.
    assert_eq!(ran_a.load(Ordering::SeqCst), 1);
    assert_eq!(ran_b.load(Ordering::SeqCst), 1);
    assert_eq!(ran_c.load(Ordering::SeqCst), 1);

    let snap_end = s2.inspect().await.unwrap();
    assert_eq!(snap_end.last_role, Some(Role::Assistant));
    assert!(snap_end.unanswered_calls.is_empty());
}

#[tokio::test]
async fn hook_cx_suspend_pauses_before_model_call_and_flushes_state() {
    let store = mem();
    let id = SessionId::from("s-cx-suspend");
    let p = ScriptedProvider::new().text("after gate");
    let gate_open = Arc::new(AtomicBool::new(false));
    let gate = gate_open.clone();

    let agent = Agent::new("x").on(move |e: hook::Step, cx: HookCx| {
        let gate = gate.clone();
        async move {
            if !gate.load(Ordering::SeqCst) {
                cx.set_state("paused_at_step", cx.step().unwrap_or(0));
                cx.suspend("gate", json!({ "wait": true }));
            }
            e
        }
    });

    let rt = runtime(&p, store);
    let s = rt.session(&agent, id);
    let outcome = s.prompt("go").await.unwrap().wait().await.unwrap();
    let susp = outcome.into_suspended().expect("suspended before model");
    assert_eq!(susp.kind, "gate");
    assert_eq!(susp.data, json!({ "wait": true }));
    assert!(p.requests().is_empty());
    assert_eq!(s.state::<usize>("paused_at_step").await.unwrap(), Some(1));

    gate_open.store(true, Ordering::SeqCst);
    let reply = s
        .resume()
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(reply.text, "after gate");
    assert_eq!(p.requests().len(), 1);
}

#[tokio::test]
async fn hook_cx_stop_takes_precedence_over_suspend_and_suspend_with_abort_suspends() {
    // 1. stop beats suspend when both are requested.
    let p = ScriptedProvider::new().text("never");
    let agent = Agent::new("x").on(|e: hook::Step, cx: HookCx| async move {
        cx.suspend("wait", json!({}));
        cx.stop("limit", json!({ "n": 1 }));
        e
    });
    let rt = runtime(&p, mem());
    let s = rt.session(&agent, SessionId::new());
    let r = s.prompt("go").await.unwrap().wait().await;
    assert!(matches!(r, Err(Error::Stopped(s)) if s.kind == "limit"));

    // 2. suspend + abort during a hanging model call ends as Suspended, not Aborted.
    let p = ScriptedProvider::new().hangs();
    let agent = Agent::new("x").on(|ev: Event, cx: HookCx| async move {
        if matches!(ev, Event::StepStarted { .. }) {
            cx.suspend("cut_short", json!({"reason": "budget"}));
            cx.abort().abort();
        }
    });
    let rt = runtime(&p, mem());
    let s = rt.session(&agent, SessionId::new());
    let outcome = s.prompt("go").await.unwrap().wait().await.unwrap();
    let susp = outcome.into_suspended().expect("suspended");
    assert_eq!(susp.kind, "cut_short");
    assert_eq!(susp.data, json!({"reason": "budget"}));
}

#[tokio::test]
async fn hook_cx_boundary_getters_and_tool_result_writes_stay_in_sync() {
    let store = mem();
    let id = SessionId::from("s-getters");

    type Pairs = Vec<(String, Value)>;
    type Bounds = (Option<String>, Option<String>, Option<String>, usize);

    let observed_writes: Arc<Mutex<Vec<(Pairs, Pairs)>>> = Arc::default();
    let ow = observed_writes.clone();
    let observed_bounds: Arc<Mutex<Vec<Bounds>>> = Arc::default();
    let ob = observed_bounds.clone();

    let writer = Tool::new("write_state", "writes state and custom").run_json(
        json!({"type": "object"}),
        |_, cx: ToolCx| async move {
            cx.set_state("counter", 42);
            cx.custom("note", json!({"tag": "v1"}));
            Ok("wrote")
        },
    );

    let agent = Agent::new("x")
        .tool(writer)
        .on(move |e: hook::ToolCall, cx: HookCx| {
            let ob = ob.clone();
            async move {
                ob.lock().unwrap().push((
                    cx.leaf().map(str::to_string),
                    cx.last_message_entry().map(str::to_string),
                    cx.last_branch().map(str::to_string),
                    cx.entry_count(),
                ));
                hook::ToolDecision::Run(e)
            }
        })
        .on(move |e: hook::ToolResult, _cx: HookCx| {
            let ow = ow.clone();
            async move {
                ow.lock()
                    .unwrap()
                    .push((e.state_writes.clone(), e.custom.clone()));
                e
            }
        });

    let p = ScriptedProvider::new()
        .call("write_state", json!({}))
        .text("done")
        .call("write_state", json!({}))
        .text("done2");
    let rt = runtime(&p, store.clone());
    let s = rt.session(&agent, id.clone());
    s.prompt("first").await.unwrap().wait().await.unwrap();

    // Verify ToolResult hook received the tool's state_writes and custom records.
    {
        let w = observed_writes.lock().unwrap();
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].0, vec![("counter".into(), json!(42))]);
        assert_eq!(w[0].1, vec![("note".into(), json!({"tag": "v1"}))]);
    }

    // Verify HookCx boundary getters matched the stored assistant message & entry count.
    let entries = store.load(&id).await.unwrap();
    let first_assistant_id = entries
        .iter()
        .find(
            |e| matches!(&e.record, Record::Message { message } if message.role == Role::Assistant),
        )
        .unwrap()
        .id
        .clone();
    {
        let b = observed_bounds.lock().unwrap();
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].1.as_deref(), Some(first_assistant_id.as_str()));
        assert_eq!(b[0].2, None);
        // header + user + assistant + model_call = 4 entries at the moment ToolCall ran.
        assert_eq!(b[0].3, 4);
    }

    // Branch back to the user entry and confirm `last_branch` & `entry_count` update cleanly.
    let user_id = entries
        .iter()
        .find(|e| matches!(&e.record, Record::Message { message } if message.role == Role::User))
        .unwrap()
        .id
        .clone();
    s.branch(Some(user_id)).await.unwrap();
    let snap = s.inspect().await.unwrap();
    let entries_after_branch = store.load(&id).await.unwrap();
    assert_eq!(snap.entry_count, entries_after_branch.len());
    assert!(snap.last_branch.is_some());

    s.prompt("second").await.unwrap().wait().await.unwrap();
    let b = observed_bounds.lock().unwrap();
    assert_eq!(b[1].2, snap.last_branch);
}

#[tokio::test]
async fn deterministic_child_with_id_reattaches_across_restarts() {
    let store = mem();
    let parent_id = SessionId::from("workflow-1");
    let child_id = SessionId::from("workflow-1.step-review");

    let child_agent = Agent::new("reviewer").name("reviewer");
    let p1 = ScriptedProvider::new().text("part 1");
    let rt1 = runtime(&p1, store.clone());
    let parent1 = rt1.session(&Agent::new("coord"), parent_id.clone());
    let child1 = parent1
        .child_with_id(&child_agent, child_id.clone())
        .await
        .unwrap();
    assert_eq!(child1.id(), &child_id);
    let r1 = child1
        .prompt("review diff")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(r1.text, "part 1");
    let lineage1 = child1.lineage().await.unwrap().unwrap();
    assert_eq!(lineage1.parent, parent_id);
    assert_eq!(lineage1.root, parent_id);
    assert_eq!(lineage1.depth, 1);
    assert_eq!(lineage1.origin, Origin::App);
    drop(child1);
    drop(parent1);
    drop(rt1);

    // Reopen in a brand-new Runtime using the exact same deterministic ID:
    // existing history and lineage are preserved, and no duplicate session is created.
    let p2 = ScriptedProvider::new();
    let rt2 = runtime(&p2, store.clone());
    let parent2 = rt2.session(&Agent::new("coord"), parent_id);
    let child2 = parent2
        .child_with_id(&child_agent, child_id.clone())
        .await
        .unwrap();
    assert_eq!(child2.lineage().await.unwrap(), Some(lineage1));
    let history = child2.history().await.unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[1].text(), "part 1");
    // Resuming the already-finished child returns its reply with 0 provider calls.
    let r2 = child2
        .resume()
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(r2.text, "part 1");
    assert!(p2.requests().is_empty());
    assert_eq!(store.list().await.unwrap().len(), 1);
}

#[tokio::test]
async fn unfinished_calls_continue_with_terminating_tool_ends_turn_without_model_call() {
    let store = mem();
    let id = SessionId::from("s-term");

    let finish = Tool::new("finish", "finishes the turn")
        .run_json(json!({"type": "object"}), |_, _| async {
            Ok(ToolResult::ok("finalized").terminate())
        });

    // Seed a session with an unanswered `finish` tool call.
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
            message: Message::user("go"),
        },
    );
    let assistant = Entry::new(
        Some(user.id.clone()),
        Record::Message {
            message: Message::new(
                Role::Assistant,
                vec![
                    Content::text("calling finish"),
                    Content::ToolCall {
                        id: "c1".into(),
                        name: "finish".into(),
                        input: json!({}),
                    },
                ],
            ),
        },
    );
    store.append(&id, &[header, user, assistant]).await.unwrap();

    let p = ScriptedProvider::new();
    let agent =
        Agent::new("x")
            .tool(finish)
            .on(|e: hook::UnfinishedCalls, _cx| async move {
                hook::UnfinishedDecision::Continue(e.tools)
            });
    let rt = runtime(&p, store);
    let s = rt.session(&agent, id);
    let reply = s
        .resume()
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(reply.text, "calling finish");
    assert!(p.requests().is_empty());
    let snap = s.inspect().await.unwrap();
    assert!(snap.unanswered_calls.is_empty());
    assert_eq!(snap.last_role, Some(Role::Tool));
}
