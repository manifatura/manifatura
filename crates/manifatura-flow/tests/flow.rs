use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use manifatura_actions::Actions;
use manifatura_core::{Agent, MemoryStore, Record, Runtime, SessionId, Store, Tool};
use manifatura_durable::{Durable, DurableApprovals, MemoryStorage, Resume, Storage};
use manifatura_flow::{Branch, FlowError, FlowRunner, FlowSuspended, Graph, Next, NodeId};
use manifatura_testing::ScriptedProvider;
use serde::{Deserialize, Serialize};
use serde_json::json;

fn runtime(p: &ScriptedProvider, store: Arc<dyn Store>) -> Runtime {
    Runtime::builder()
        .provider(p.clone())
        .store(store)
        .model("m")
        .build()
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct CounterState {
    count: usize,
    log: Vec<String>,
}

#[tokio::test]
async fn conditional_branching_cycles_and_max_transitions() {
    let flow = Graph::<CounterState>::new("inc")
        .node("inc", |_cx, mut s: CounterState| async move {
            s.count += 1;
            s.log.push(format!("inc-{}", s.count));
            if s.count < 3 {
                Ok((s, Next::goto("check")))
            } else {
                Ok((s, Next::End))
            }
        })
        .node("check", |_cx, mut s: CounterState| async move {
            s.log.push("check".into());
            Ok((s, Next::goto("inc")))
        })
        .build()
        .unwrap();

    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let p = ScriptedProvider::new();
    let rt = runtime(&p, store);

    // 1. Succeeds when max_transitions allows 5 node executions (inc, check, inc, check, inc).
    let s1 = rt.session(&Agent::new("flow"), SessionId::from("wf-ok"));
    let done = FlowRunner::new(flow.clone())
        .max_transitions(5)
        .run(&s1, CounterState::default())
        .await
        .unwrap()
        .into_completed()
        .expect("completed");
    assert_eq!(done.count, 3);
    assert_eq!(done.log, ["inc-1", "check", "inc-2", "check", "inc-3"]);

    // 2. Stops with MaxTransitions when limit is tighter.
    let s2 = rt.session(&Agent::new("flow"), SessionId::from("wf-limit"));
    let err = FlowRunner::new(flow)
        .max_transitions(3)
        .run(&s2, CounterState::default())
        .await
        .unwrap_err();
    assert_eq!(err, FlowError::MaxTransitions { limit: 3 });
}

#[tokio::test]
async fn parallel_branches_run_concurrently_and_join_in_order() {
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let b1 = barrier.clone();
    let b2 = barrier.clone();

    let flow = Graph::<CounterState>::new("fan")
        .parallel(
            "fan",
            vec![
                Branch::new("left", move |_cx, s: CounterState| {
                    let b1 = b1.clone();
                    async move {
                        b1.wait().await;
                        Ok(format!("L:{}", s.count))
                    }
                }),
                Branch::new("right", move |_cx, s: CounterState| {
                    let b2 = b2.clone();
                    async move {
                        b2.wait().await;
                        Ok(format!("R:{}", s.count))
                    }
                }),
            ],
            |s, results| {
                s.log = results.into_iter().collect::<Result<_, _>>()?;
                Ok(Next::End)
            },
        )
        .build()
        .unwrap();

    let rt = runtime(&ScriptedProvider::new(), Arc::new(MemoryStore::new()));
    let coord = rt.session(&Agent::new("flow"), SessionId::from("wf-par"));
    let done = FlowRunner::new(flow)
        .run(
            &coord,
            CounterState {
                count: 7,
                log: Vec::new(),
            },
        )
        .await
        .unwrap()
        .into_completed()
        .unwrap();
    assert_eq!(done.log, ["L:7", "R:7"]);
}

#[tokio::test]
async fn wait_node_suspends_and_resumes_across_runtime_restart() {
    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    struct ReviewState {
        draft: String,
        approved: bool,
        reviewer: String,
    }

    let build_flow = || {
        Graph::<ReviewState>::new("prepare")
            .node("prepare", |_cx, mut s: ReviewState| async move {
                s.draft = "release notes".into();
                Ok((s, Next::goto("gate")))
            })
            .wait_node(
                "gate",
                |s| ("human_review".into(), json!({ "draft": s.draft })),
                |s, payload| {
                    s.approved = payload["approved"].as_bool().unwrap_or(false);
                    s.reviewer = payload["by"].as_str().unwrap_or("").to_string();
                    Ok(Next::goto("publish"))
                },
            )
            .node("publish", |_cx, mut s: ReviewState| async move {
                if s.approved {
                    s.draft.push_str(" [PUBLISHED]");
                }
                Ok((s, Next::End))
            })
            .build()
            .unwrap()
    };

    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let id = SessionId::from("wf-gate");

    // Process 1: runs `prepare`, pauses at `gate`.
    {
        let rt1 = runtime(&ScriptedProvider::new(), store.clone());
        let coord1 = rt1.session(&Agent::new("flow"), id.clone());
        let runner1 = FlowRunner::new(build_flow());
        let out1 = runner1.run(&coord1, ReviewState::default()).await.unwrap();
        assert_eq!(
            out1.suspended(),
            Some(&FlowSuspended::Gate {
                node: NodeId::from("gate"),
                kind: "human_review".into(),
                data: json!({ "draft": "release notes" }),
            })
        );
        // Resuming without payload stays suspended idempotently.
        let out_again = runner1.resume(&coord1, None).await.unwrap();
        assert!(matches!(
            out_again.suspended(),
            Some(FlowSuspended::Gate { .. })
        ));
    }

    // Process 2: fresh Runtime resumes with human answer and finishes.
    let rt2 = runtime(&ScriptedProvider::new(), store);
    let coord2 = rt2.session(&Agent::new("flow"), id);
    let done = FlowRunner::new(build_flow())
        .resume(&coord2, Some(json!({ "approved": true, "by": "alice" })))
        .await
        .unwrap()
        .into_completed()
        .expect("completed");
    assert_eq!(done.draft, "release notes [PUBLISHED]");
    assert!(done.approved);
    assert_eq!(done.reviewer, "alice");
}

#[tokio::test]
async fn agent_node_composes_with_manifatura_durable_across_restarts() {
    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    struct DeployState {
        report: String,
        finished: bool,
    }

    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let durable = Durable::new(storage.clone(), None, |r| async move {
        match r.call.name.as_str() {
            "read" => Resume::RunAgain,
            _ => Resume::Suspend {
                kind: "interrupted".into(),
                data: json!({ "tool": r.call.name }),
            },
        }
    });
    let runtime = |p: &ScriptedProvider, store: Arc<dyn Store>| {
        Runtime::builder()
            .provider(p.clone())
            .runner(Actions::new(durable.clone()))
            .store(store)
            .model("m")
            .build()
    };
    let id = SessionId::from("wf-deploy");

    let read_runs = Arc::new(AtomicUsize::new(0));
    let deploy_runs = Arc::new(AtomicUsize::new(0));

    let approvals = DurableApprovals::new(storage);
    let build_flow = |read_runs: Arc<AtomicUsize>, deploy_runs: Arc<AtomicUsize>| {
        let read =
            Tool::new("read", "reads config").run_json(json!({"type": "object"}), move |_, _| {
                read_runs.fetch_add(1, Ordering::SeqCst);
                async { Ok("cfg=prod") }
            });
        let deploy =
            Tool::new("deploy", "deploys").run_json(json!({"type": "object"}), move |_, _| {
                deploy_runs.fetch_add(1, Ordering::SeqCst);
                async { Ok("deployed-v2") }
            });
        let agent = Agent::new("Deploy safely.")
            .name("deployer")
            .tool(read)
            .tool(deploy)
            .hooks(durable.hooks())
            .hooks(durable.gates([approvals.gate_by(|a| a.name == "deploy", "approval")]));

        Graph::<DeployState>::new("run_agent")
            .agent_node(
                "run_agent",
                move |_| agent.clone(),
                |_| "Check config and deploy.",
                |s, reply| {
                    s.report = reply.text;
                    Ok(Next::goto("finalize"))
                },
            )
            .node("finalize", |_cx, mut s: DeployState| async move {
                s.finished = true;
                Ok((s, Next::End))
            })
            .build()
            .unwrap()
    };

    // Process 1: child agent runs `read`, then suspends on `deploy` approval.
    let (child_id, token) = {
        let p1 = ScriptedProvider::new().calls(&[("read", json!({})), ("deploy", json!({}))]);
        let rt1 = runtime(&p1, store.clone());
        let coord1 = rt1.session(&Agent::new("flow"), id.clone());
        let runner1 = FlowRunner::new(build_flow(read_runs.clone(), deploy_runs.clone()));
        let susp = runner1
            .run(&coord1, DeployState::default())
            .await
            .unwrap()
            .into_suspended()
            .expect("suspended in child");
        match susp {
            FlowSuspended::Child {
                node,
                child_session,
                kind,
                data,
                ..
            } => {
                assert_eq!(node, NodeId::from("run_agent"));
                assert_eq!(kind, "approval");
                assert_eq!(read_runs.load(Ordering::SeqCst), 1);
                assert_eq!(deploy_runs.load(Ordering::SeqCst), 0);
                (child_session, data["token"].as_str().unwrap().to_string())
            }
            other => panic!("expected Child suspension, got {other:?}"),
        }
    };

    // Process 2: approve `deploy`, reopen coordinator, resume flow.
    approvals.allow(&token).await.unwrap();
    let p2 = ScriptedProvider::new().text("Deployment complete.");
    let rt2 = runtime(&p2, store.clone());
    let coord2 = rt2.session(&Agent::new("flow"), id);
    let done = FlowRunner::new(build_flow(read_runs.clone(), deploy_runs.clone()))
        .resume(&coord2, None)
        .await
        .unwrap()
        .into_completed()
        .expect("completed");

    assert_eq!(done.report, "Deployment complete.");
    assert!(done.finished);
    // `read` replayed from journal (still 1); `deploy` ran once.
    assert_eq!(read_runs.load(Ordering::SeqCst), 1);
    assert_eq!(deploy_runs.load(Ordering::SeqCst), 1);
    // Coordinator + exact same child session (no duplicate child created on resume).
    let sessions = store.list().await.unwrap();
    assert_eq!(sessions.len(), 2);
    assert!(sessions.iter().any(|m| m.id == child_id));
}

#[tokio::test]
async fn session_branch_rewinds_workflow_state_and_cursor_together() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let id = SessionId::from("wf-branch");
    let step1_runs = Arc::new(AtomicUsize::new(0));

    let s1_runs = step1_runs.clone();
    let flow_v1 = Graph::<CounterState>::new("step1")
        .node("step1", move |_cx, mut s: CounterState| {
            let runs = s1_runs.clone();
            async move {
                runs.fetch_add(1, Ordering::SeqCst);
                s.count = 10;
                s.log.push("step1".into());
                Ok((s, Next::goto("step2")))
            }
        })
        .node("step2", |_cx, mut s: CounterState| async move {
            s.count += 1;
            s.log.push("step2-v1".into());
            Ok((s, Next::End))
        })
        .build()
        .unwrap();

    let rt = runtime(&ScriptedProvider::new(), store.clone());
    let coord = rt.session(&Agent::new("flow"), id.clone());
    let done_v1 = FlowRunner::new(flow_v1)
        .run(&coord, CounterState::default())
        .await
        .unwrap()
        .into_completed()
        .unwrap();
    assert_eq!(done_v1.count, 11);
    assert_eq!(done_v1.log, ["step1", "step2-v1"]);

    // Find the `flow.step` entry right after `step1` and branch back to it.
    let entries = store.load(&id).await.unwrap();
    let after_step1 = entries
        .iter()
        .find(|e| {
            matches!(
                &e.record,
                Record::Custom { kind, data } if kind == "flow.step" && data["node"] == "step1"
            )
        })
        .unwrap()
        .id
        .clone();
    coord.branch(Some(after_step1)).await.unwrap();

    // Resume with an updated `step2-v2`: `step1` does NOT re-run; state starts at count=10.
    let s1_runs2 = step1_runs.clone();
    let flow_v2 = Graph::<CounterState>::new("step1")
        .node("step1", move |_cx, mut s: CounterState| {
            let runs = s1_runs2.clone();
            async move {
                runs.fetch_add(1, Ordering::SeqCst);
                s.count = 999;
                Ok((s, Next::goto("step2")))
            }
        })
        .node("step2", |_cx, mut s: CounterState| async move {
            s.count += 5;
            s.log.push("step2-v2".into());
            Ok((s, Next::End))
        })
        .build()
        .unwrap();

    let done_v2 = FlowRunner::new(flow_v2)
        .resume(&coord, None)
        .await
        .unwrap()
        .into_completed()
        .unwrap();
    assert_eq!(step1_runs.load(Ordering::SeqCst), 1);
    assert_eq!(done_v2.count, 15);
    assert_eq!(done_v2.log, ["step1", "step2-v2"]);
}

#[tokio::test]
async fn graph_validation_and_uninitialized_resume_errors() {
    // Missing entry node.
    let missing = Graph::<CounterState>::new("nope").build().unwrap_err();
    assert_eq!(missing, FlowError::MissingNode(NodeId::from("nope")));

    // Duplicate node id.
    let dup = Graph::<CounterState>::new("a")
        .node("a", |_cx, s: CounterState| async { Ok((s, Next::End)) })
        .node("a", |_cx, s: CounterState| async { Ok((s, Next::End)) })
        .build()
        .unwrap_err();
    assert_eq!(dup, FlowError::DuplicateNode(NodeId::from("a")));

    // Resuming an uninitialized session returns NotInitialized.
    let flow = Graph::<CounterState>::new("a")
        .node("a", |_cx, s: CounterState| async { Ok((s, Next::End)) })
        .build()
        .unwrap();
    let rt = runtime(&ScriptedProvider::new(), Arc::new(MemoryStore::new()));
    let coord = rt.session(&Agent::new("flow"), SessionId::from("wf-empty"));
    let err = FlowRunner::new(flow)
        .resume(&coord, None)
        .await
        .unwrap_err();
    assert_eq!(err, FlowError::NotInitialized);
}

#[tokio::test]
async fn model_node_routes_deterministically_with_typed_structured_output() {
    use manifatura_core::{Message, ModelRequest, OutputFormat};
    use schemars::JsonSchema;

    #[derive(Deserialize, JsonSchema)]
    struct Decision {
        target: String,
    }

    let flow = Graph::<CounterState>::new("classify")
        .model_node::<Decision, _, _>(
            "classify",
            |_s| ModelRequest::new("m", vec![Message::user("route this")]),
            |s, d| {
                s.log.push(format!("classified:{}", d.target));
                Ok(Next::goto(d.target))
            },
        )
        .node("fast_lane", |_cx, mut s: CounterState| async move {
            s.count = 42;
            Ok((s, Next::End))
        })
        .build()
        .unwrap();

    let p = ScriptedProvider::new().text(r#"{"target":"fast_lane"}"#);
    let rt = runtime(&p, Arc::new(MemoryStore::new()));
    let coord = rt.session(&Agent::new("flow"), SessionId::from("wf-model"));
    let done = FlowRunner::new(flow)
        .run(&coord, CounterState::default())
        .await
        .unwrap()
        .into_completed()
        .unwrap();
    assert_eq!(done.count, 42);
    assert_eq!(done.log, ["classified:fast_lane"]);
    let reqs = p.requests();
    assert!(matches!(
        reqs[0].output,
        Some(OutputFormat::JsonSchema { ref name, strict: true, .. }) if name == "Decision"
    ));
}

/// A state with a field too large to store again at every step.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Doc {
    body: String,
    note: Option<String>,
    n: usize,
}

fn ask_flow(agent: Agent) -> manifatura_flow::Flow<CounterState> {
    Graph::<CounterState>::new("ask")
        .agent_node(
            "ask",
            move |_| agent.clone(),
            |s| format!("question {}", s.count),
            |s, reply| {
                s.log.push(reply.text);
                Ok(Next::End)
            },
        )
        .build()
        .unwrap()
}

#[tokio::test]
async fn each_run_on_a_session_gets_children_of_its_own() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let p = ScriptedProvider::new().text("one").text("two");
    let runner = FlowRunner::new(ask_flow(Agent::new("x")));
    for (count, answer) in [(1, "one"), (2, "two")] {
        // A runtime each: the second run finds the first in the store.
        let coord = runtime(&p, store.clone()).session(&Agent::new("flow"), SessionId::from("wf"));
        let start = CounterState {
            count,
            log: Vec::new(),
        };
        let done = runner.run(&coord, start).await.unwrap();
        assert_eq!(done.into_completed().unwrap().log, [answer]);
    }
    assert_eq!(p.requests().len(), 2);
    assert_eq!(p.requests()[1].messages[0].text(), "question 2");
}

#[tokio::test]
async fn a_step_stores_only_the_fields_it_changed() {
    let flow = Graph::<Doc>::new("inc")
        .node("inc", |_, mut s: Doc| async move {
            s.n += 1;
            s.note = s.n.is_multiple_of(2).then(|| "even".into());
            let next = if s.n < 10 {
                Next::goto("inc")
            } else {
                Next::goto("gate")
            };
            Ok((s, next))
        })
        .wait_node("gate", |_| ("ok".into(), json!({})), |_, _| Ok(Next::End))
        .build()
        .unwrap();
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let id = SessionId::from("wf-doc");
    let start = Doc {
        body: "x".repeat(100_000),
        ..Doc::default()
    };
    let expected = Doc {
        n: 10,
        note: Some("even".into()),
        ..start.clone()
    };
    let runner = FlowRunner::new(flow);
    let p = ScriptedProvider::new();
    let coord = runtime(&p, store.clone()).session(&Agent::new("flow"), id.clone());
    runner.run(&coord, start).await.unwrap();
    let entries = store.load(&id).await.unwrap();
    let bytes: usize = entries
        .iter()
        .map(|e| serde_json::to_string(e).unwrap().len())
        .sum();
    assert!(bytes < 110_000, "stored {bytes} bytes");

    // Another process folds the same state back.
    let coord = runtime(&p, store).session(&Agent::new("flow"), id);
    let done = runner.resume(&coord, Some(json!({}))).await.unwrap();
    assert_eq!(done.into_completed().unwrap(), expected);
}

#[tokio::test]
async fn a_state_that_is_no_object_is_kept_whole() {
    let flow = Graph::<Option<usize>>::new("inc")
        .node("inc", |_, s: Option<usize>| async move {
            let next = if s.is_none() {
                Next::End
            } else {
                Next::goto("inc")
            };
            Ok((s.and_then(|n| n.checked_sub(1)), next))
        })
        .build()
        .unwrap();
    let rt = runtime(&ScriptedProvider::new(), Arc::new(MemoryStore::new()));
    let coord = rt.session(&Agent::new("flow"), SessionId::from("wf-opt"));
    let runner = FlowRunner::new(flow);
    runner.run(&coord, Some(1)).await.unwrap();
    let again = runner.resume(&coord, None).await.unwrap();
    assert_eq!(again.into_completed(), Some(None));
}

#[tokio::test]
async fn a_failed_branch_leaves_the_others_to_finish() {
    let flow = Graph::<CounterState>::new("search")
        .parallel(
            "search",
            vec![
                Branch::new("bad", |_, _| async { Err("timed out".to_string()) }),
                Branch::new("good", |_, _| async {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    Ok("evidence".to_string())
                }),
            ],
            |s: &mut CounterState, results| {
                s.log = results
                    .into_iter()
                    .map(|r| r.unwrap_or_else(|e| format!("missing: {e}")))
                    .collect();
                Ok(Next::End)
            },
        )
        .build()
        .unwrap();
    let rt = runtime(&ScriptedProvider::new(), Arc::new(MemoryStore::new()));
    let coord = rt.session(&Agent::new("flow"), SessionId::from("wf-partial"));
    let done = FlowRunner::new(flow)
        .run(&coord, CounterState::default())
        .await
        .unwrap();
    assert_eq!(done.state().log, ["missing: timed out", "evidence"]);
}

#[tokio::test]
async fn dropping_a_run_aborts_its_child_and_resuming_asks_again() {
    use manifatura_core::StopReason;
    use manifatura_core::{Content, Message, Role};
    use std::time::Duration;

    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let id = SessionId::from("wf-drop");
    let p = ScriptedProvider::new().hangs().text("whole answer");
    let rt = runtime(&p, store.clone());
    let coord = rt.session(&Agent::new("flow"), id.clone());
    let runner = FlowRunner::new(ask_flow(Agent::new("x")));
    let run = runner.run(&coord, CounterState::default());
    assert!(
        tokio::time::timeout(Duration::from_millis(50), run)
            .await
            .is_err()
    );

    let child = store
        .list()
        .await
        .unwrap()
        .into_iter()
        .find(|m| m.id != id)
        .unwrap()
        .id;
    // The aborted turn ends by itself: its session closes and gives up the live handle.
    let child = rt.session(&Agent::new("x"), child);
    tokio::time::timeout(Duration::from_secs(1), child.inspect())
        .await
        .expect("the child's turn was aborted")
        .unwrap();
    assert_eq!(p.requests().len(), 1);

    // As when the abort cut a reply short: its text is recorded, with a call that says so.
    let partial = manifatura_core::Entry::new(
        child.inspect().await.unwrap().leaf,
        Record::Message {
            message: Message::new(Role::Assistant, vec![Content::text("half an ans")]),
        },
    );
    drop((child, coord, rt));
    let child_id = store
        .list()
        .await
        .unwrap()
        .into_iter()
        .find(|m| m.id != id)
        .unwrap()
        .id;
    let call = Record::ModelCall {
        call: manifatura_core::ModelCall {
            stop: StopReason::Aborted,
            ..serde_json::from_value(json!({
                "model": "m",
                "usage": { "input": 1, "output": 1 },
                "timing": manifatura_core::Timing::default(),
                "stop": StopReason::Stop,
            }))
            .unwrap()
        },
    };
    let call = manifatura_core::Entry::new(Some(partial.id.clone()), call);
    store.append(&child_id, &[partial, call]).await.unwrap();

    let coord = runtime(&p, store).session(&Agent::new("flow"), id);
    let done = runner.resume(&coord, None).await.unwrap();
    assert_eq!(done.into_completed().unwrap().log, ["whole answer"]);
}

#[tokio::test]
async fn hooks_see_a_model_node_and_resuming_a_bad_reply_asks_again() {
    use manifatura_core::{Message, ModelRequest, Role, hook};

    #[derive(Deserialize, schemars::JsonSchema)]
    struct Decision {
        ok: bool,
    }
    let flow = Graph::<CounterState>::new("decide")
        .model_node::<Decision, _, _>(
            "decide",
            |_| {
                ModelRequest::new(
                    "small",
                    vec![
                        Message::user("first"),
                        Message::new(Role::Assistant, vec![manifatura_core::Content::text("mid")]),
                        Message::user("last"),
                    ],
                )
                .system("Decide.")
            },
            |s, d| {
                s.count = d.ok.into();
                Ok(Next::End)
            },
        )
        .build()
        .unwrap();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    let p = ScriptedProvider::new()
        .text("not json")
        .text(r#"{"ok":true}"#);
    let rt = Runtime::builder()
        .provider(p.clone())
        .store(Arc::new(MemoryStore::new()))
        .on(move |e: hook::Request, _| {
            log.lock()
                .unwrap()
                .push((e.request.model.clone(), e.request.messages.len()));
            async move { e }
        })
        .build();
    let coord = rt.session(&Agent::new("flow"), SessionId::from("wf-decide"));
    let runner = FlowRunner::new(flow);
    let err = runner
        .run(&coord, CounterState::default())
        .await
        .unwrap_err();
    assert!(matches!(err, FlowError::Node { .. }), "{err}");
    let done = runner.resume(&coord, None).await.unwrap();
    assert_eq!(done.state().count, 1);
    assert_eq!(
        *seen.lock().unwrap(),
        [("small".to_string(), 3), ("small".to_string(), 3)]
    );
    assert_eq!(p.requests()[1].system, "Decide.");
}

#[tokio::test]
async fn an_agent_node_follows_the_state_and_knows_what_came_before() {
    use manifatura_core::Message;
    use manifatura_flow::Prompt;

    let flow = Graph::<CounterState>::new("ask")
        .agent_node(
            "ask",
            |s| Agent::new(format!("Speak like number {}.", s.count)),
            |s| {
                Prompt::from("And then?").after(vec![
                    Message::user(s.log[0].clone()),
                    Message::assistant("Once."),
                ])
            },
            |s, reply| {
                s.log.push(reply.text);
                let again = s.count < 2;
                s.count += 1;
                Ok(if again { Next::goto("ask") } else { Next::End })
            },
        )
        .build()
        .unwrap();
    let p = ScriptedProvider::new().text("one").text("two");
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let coord = runtime(&p, store.clone()).session(&Agent::new("flow"), SessionId::from("wf"));
    let start = CounterState {
        count: 1,
        log: vec!["Tell me a story.".into()],
    };
    let runner = FlowRunner::new(flow);
    runner.run(&coord, start).await.unwrap();
    let requests = p.requests();
    assert_eq!(requests[0].system, "Speak like number 1.");
    assert_eq!(requests[1].system, "Speak like number 2.");
    for r in &requests {
        let said: Vec<_> = r.messages.iter().map(|m| m.text()).collect();
        assert_eq!(said, ["Tell me a story.", "Once.", "And then?"]);
    }
    // The child records its own turn only.
    for child in store.list().await.unwrap() {
        if child.id != *coord.id() {
            let entries = store.load(&child.id).await.unwrap();
            assert!(!serde_json::to_string(&entries).unwrap().contains("Once."));
        }
    }
}

#[tokio::test]
async fn the_app_can_follow_what_a_node_writes() {
    use manifatura_core::Event;

    let p = ScriptedProvider::new().text("a whole answer");
    let coord = runtime(&p, Arc::new(MemoryStore::new()))
        .session(&Agent::new("flow"), SessionId::from("wf-follow"));
    let (told, mut heard) = tokio::sync::mpsc::unbounded_channel();
    let runner = FlowRunner::new(ask_flow(Agent::new("x"))).on_child(move |node, child| {
        assert_eq!(node.as_str(), "ask");
        let (mut events, told) = (child.subscribe(), told.clone());
        tokio::spawn(async move {
            while let Ok(event) = events.recv().await {
                match event {
                    Event::TextDelta { text, .. } => told.send(text).unwrap(),
                    Event::TurnCompleted { .. } => break,
                    _ => {}
                }
            }
        });
    });
    runner.run(&coord, CounterState::default()).await.unwrap();
    drop(runner);
    let mut text = String::new();
    while let Some(t) = heard.recv().await {
        text += &t;
    }
    assert_eq!(text, "a whole answer");
}
