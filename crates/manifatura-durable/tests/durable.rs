use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use manifatura_core::{
    Agent, Content, Entry, MemoryStore, Message, RECORD_VERSION, Record, Role, Runtime, SessionId,
    Store, Tool, ToolCx, ToolResult, new_id,
};
use manifatura_durable::{
    BatchKey, CallRecord, CrashRecovery, Durable, DurableApprovals, FileJournal, Journal,
    MemoryJournal,
};
use manifatura_testing::ScriptedProvider;
use serde_json::json;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("manifatura-durable-{prefix}-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn runtime(p: &ScriptedProvider, store: Arc<dyn Store>) -> Runtime {
    Runtime::builder()
        .provider(p.clone())
        .store(store)
        .model("m")
        .build()
}

fn counting_tool(name: &str, count: Arc<AtomicUsize>, out: &str) -> Tool {
    let out = out.to_string();
    Tool::new(name, "test tool").run_json(json!({"type": "object"}), move |_, _| {
        count.fetch_add(1, Ordering::SeqCst);
        let out = out.clone();
        async move { Ok(out) }
    })
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn memory_and_file_journals_pass_conformance_checks() {
    use manifatura_durable::testing::JournalChecks;

    let mem_report = JournalChecks::new(|| async {
        let j: Arc<dyn Journal> = Arc::new(MemoryJournal::new());
        j
    })
    .run()
    .await;
    mem_report.assert_passed();
    assert_eq!(mem_report.passed.len(), 4);

    let dirs = Arc::new(std::sync::Mutex::new(Vec::<TempDir>::new()));
    let dirs_make = dirs.clone();
    let file_report = JournalChecks::new(move || {
        let dirs_make = dirs_make.clone();
        async move {
            let tmp = TempDir::new("checks");
            let j: Arc<dyn Journal> = Arc::new(FileJournal::open(&tmp.0).unwrap());
            dirs_make.lock().unwrap().push(tmp);
            j
        }
    })
    .run()
    .await;
    file_report.assert_passed();
    assert_eq!(file_report.passed.len(), 4);
}

#[tokio::test]
async fn file_journal_survives_full_restart_replays_state_and_gcs_after_commit() {
    let tmp = TempDir::new("restart");
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let session_id = SessionId::from("job-restart");

    let read_runs = Arc::new(AtomicUsize::new(0));
    let exec_runs = Arc::new(AtomicUsize::new(0));
    let tail_runs = Arc::new(AtomicUsize::new(0));

    let make_agent = |journal: Arc<dyn Journal>,
                      read_runs: Arc<AtomicUsize>,
                      exec_runs: Arc<AtomicUsize>,
                      tail_runs: Arc<AtomicUsize>| {
        let approvals = DurableApprovals::new(journal.clone());
        let durable = Durable::new(journal)
            .idempotent_tools(["read", "tail"])
            .gate(approvals.gate_by(|c| c.name == "exec", "approval"));
        let read_tool = Tool::new("read", "reads and sets state").run_json(
            json!({"type": "object"}),
            move |_, cx: ToolCx| {
                read_runs.fetch_add(1, Ordering::SeqCst);
                async move {
                    cx.set_state("read_done", true);
                    cx.custom("audit.read", json!({"ok": true}));
                    Ok("file-contents")
                }
            },
        );
        Agent::new("worker")
            .tool(read_tool)
            .tool(counting_tool("exec", exec_runs, "exec-ok"))
            .tool(counting_tool("tail", tail_runs, "tail-ok"))
            .hooks(durable.hooks())
    };

    // Process 1: model emits [read, exec, tail]. `read` completes and checkpoints; `exec` suspends.
    let token = {
        let j1: Arc<dyn Journal> = Arc::new(FileJournal::open(&tmp.0).unwrap());
        let p1 = ScriptedProvider::new().calls(&[
            ("read", json!({})),
            ("exec", json!({"cmd": "deploy"})),
            ("tail", json!({})),
        ]);
        let rt1 = runtime(&p1, store.clone());
        let agent1 = make_agent(
            j1.clone(),
            read_runs.clone(),
            exec_runs.clone(),
            tail_runs.clone(),
        );
        let s1 = rt1.session(&agent1, session_id.clone());
        let susp = s1
            .prompt("ship it")
            .await
            .unwrap()
            .wait()
            .await
            .unwrap()
            .into_suspended()
            .expect("suspended on exec");
        assert_eq!(susp.kind, "approval");
        assert_eq!(read_runs.load(Ordering::SeqCst), 1);
        assert_eq!(exec_runs.load(Ordering::SeqCst), 0);
        assert_eq!(tail_runs.load(Ordering::SeqCst), 0);

        // Calling resume before answering is idempotent: re-suspends with the same token.
        let susp_again = s1
            .resume()
            .await
            .unwrap()
            .wait()
            .await
            .unwrap()
            .into_suspended()
            .expect("still suspended");
        assert_eq!(susp_again.data["token"], susp.data["token"]);
        assert_eq!(j1.list_waiting(None).await.unwrap().len(), 1);
        susp.data["token"].as_str().unwrap().to_string()
    };

    // Process 2: reopen FileJournal from disk, inspect pending waits, approve, and resume.
    let j2: Arc<dyn Journal> = Arc::new(FileJournal::open(&tmp.0).unwrap());
    let approvals2 = DurableApprovals::new(j2.clone());
    let pending = approvals2.pending(None).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].token, token);
    assert_eq!(pending[0].session, session_id);
    assert_eq!(pending[0].tool, "exec");

    let answered = approvals2.allow(&token).await.unwrap();
    assert_eq!(answered.session, session_id);

    let p2 = ScriptedProvider::new().text("deployed cleanly");
    let rt2 = runtime(&p2, store.clone());
    let agent2 = make_agent(
        j2.clone(),
        read_runs.clone(),
        exec_runs.clone(),
        tail_runs.clone(),
    );
    let s2 = rt2.session(&agent2, session_id.clone());
    let reply = s2
        .resume()
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .expect("replied");
    assert_eq!(reply.text, "deployed cleanly");

    // `read` was replayed from journal (still 1); `exec` and `tail` ran once each.
    assert_eq!(read_runs.load(Ordering::SeqCst), 1);
    assert_eq!(exec_runs.load(Ordering::SeqCst), 1);
    assert_eq!(tail_runs.load(Ordering::SeqCst), 1);

    // `read`'s state write and custom record were faithfully replayed into the session.
    assert_eq!(s2.state::<bool>("read_done").await.unwrap(), Some(true));
    let entries = store.load(&session_id).await.unwrap();
    assert!(
        entries
            .iter()
            .any(|e| matches!(&e.record, Record::Custom { kind, .. } if kind == "audit.read"))
    );

    // Ephemeral journal file was garbage-collected once Role::Tool committed.
    assert!(j2.list_waiting(None).await.unwrap().is_empty());
    let remaining_files: Vec<_> = std::fs::read_dir(&tmp.0).unwrap().collect();
    assert!(remaining_files.is_empty(), "journal dir not cleaned up");
}

#[tokio::test]
async fn approvals_deny_and_supply_result_skip_tool_execution() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let journal: Arc<dyn Journal> = Arc::new(MemoryJournal::new());
    let approvals = DurableApprovals::new(journal.clone());
    let runs = Arc::new(AtomicUsize::new(0));

    let durable = Durable::new(journal).gate(approvals.gate_by(|c| c.name == "danger", "approval"));
    let agent = Agent::new("x")
        .tool(counting_tool("danger", runs.clone(), "should-not-run"))
        .hooks(durable.hooks());

    // 1. Deny
    let p = ScriptedProvider::new()
        .call("danger", json!({}))
        .text("understood, denied");
    let rt = runtime(&p, store.clone());
    let s = rt.session(&agent, SessionId::from("s-deny"));
    let susp = s
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_suspended()
        .unwrap();
    approvals
        .deny(susp.data["token"].as_str().unwrap(), "not allowed")
        .await
        .unwrap();
    let reply = s
        .resume()
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(reply.text, "understood, denied");
    assert_eq!(runs.load(Ordering::SeqCst), 0);

    // 2. Supply synthetic result
    let p2 = ScriptedProvider::new()
        .call("danger", json!({}))
        .text("got cached output");
    let rt2 = runtime(&p2, store);
    let s2 = rt2.session(&agent, SessionId::from("s-result"));
    let susp2 = s2
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_suspended()
        .unwrap();
    approvals
        .supply_result(
            susp2.data["token"].as_str().unwrap(),
            ToolResult::ok("manual-override"),
        )
        .await
        .unwrap();
    let reply2 = s2
        .resume()
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(reply2.text, "got cached output");
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    let reqs = p2.requests();
    let tool_msg = reqs[1]
        .messages
        .iter()
        .find(|m| m.role == Role::Tool)
        .unwrap();
    assert!(matches!(
        &tool_msg.content[0],
        Content::ToolResult { output, is_error: false, .. } if output == "manual-override"
    ));
}

#[tokio::test]
async fn crash_recovery_retries_idempotent_and_guards_side_effecting_calls() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let journal: Arc<dyn Journal> = Arc::new(MemoryJournal::new());
    let id = SessionId::from("s-crash");

    // Seed a session whose process died mid-batch while `read` and `charge` were both `Started`.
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
            message: Message::user("bill user"),
        },
    );
    let assistant = Entry::new(
        Some(user.id.clone()),
        Record::Message {
            message: Message::new(
                Role::Assistant,
                vec![
                    Content::ToolCall {
                        id: "c-read".into(),
                        name: "read".into(),
                        input: json!({}),
                    },
                    Content::ToolCall {
                        id: "c-charge".into(),
                        name: "charge".into(),
                        input: json!({"amount": 50}),
                    },
                ],
            ),
        },
    );
    let msg_id = assistant.id.clone();
    store.append(&id, &[header, user, assistant]).await.unwrap();

    let key = BatchKey::new(id.clone(), &msg_id, None);
    journal
        .record_call(&key, "c-read", "read", CallRecord::Started)
        .await
        .unwrap();
    journal
        .record_call(&key, "c-charge", "charge", CallRecord::Started)
        .await
        .unwrap();

    let read_runs = Arc::new(AtomicUsize::new(0));
    let charge_runs = Arc::new(AtomicUsize::new(0));
    let durable = Durable::new(journal.clone()).idempotent_tools(["read"]);
    let agent = Agent::new("x")
        .tool(counting_tool("read", read_runs.clone(), "ok-read"))
        .tool(counting_tool("charge", charge_runs.clone(), "charged"))
        .hooks(durable.hooks());

    let p = ScriptedProvider::new().text("handled safely");
    let rt = runtime(&p, store);
    let s = rt.session(&agent, id);

    // On resume: `read` retries automatically (idempotent), while `charge` suspends as
    // `"durable.interrupted"` instead of double-charging.
    let susp = s
        .resume()
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_suspended()
        .expect("charge suspended for confirmation");
    assert_eq!(susp.kind, "durable.interrupted");
    assert_eq!(read_runs.load(Ordering::SeqCst), 1);
    assert_eq!(charge_runs.load(Ordering::SeqCst), 0);

    // Operator verifies payment already went through externally and denies re-running `charge`.
    let token = susp.data["token"].as_str().unwrap();
    DurableApprovals::new(journal)
        .deny(token, "already billed")
        .await
        .unwrap();
    let reply = s
        .resume()
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(reply.text, "handled safely");
    assert_eq!(read_runs.load(Ordering::SeqCst), 1);
    assert_eq!(charge_runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn custom_on_crash_policy_and_branch_invalidation() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let journal: Arc<dyn Journal> = Arc::new(MemoryJournal::new());
    let id = SessionId::from("s-branch");

    let read_runs = Arc::new(AtomicUsize::new(0));
    let exec_runs = Arc::new(AtomicUsize::new(0));
    let approvals = DurableApprovals::new(journal.clone());
    let durable = Durable::new(journal.clone())
        .on_crash(|call| CrashRecovery::Deny(format!("crash-denied {}", call.name)))
        .gate(approvals.gate_by(|c| c.name == "exec", "approval"));
    let agent = Agent::new("x")
        .tool(counting_tool("read", read_runs.clone(), "r1"))
        .tool(counting_tool("exec", exec_runs.clone(), "e1"))
        .hooks(durable.hooks());

    let p = ScriptedProvider::new()
        .calls(&[("read", json!({})), ("exec", json!({}))])
        .text("done");
    let rt = runtime(&p, store);
    let s = rt.session(&agent, id);

    // First run: `read` finishes & checkpoints, `exec` suspends.
    let susp = s
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_suspended()
        .unwrap();
    assert_eq!(read_runs.load(Ordering::SeqCst), 1);
    let snap = s.inspect().await.unwrap();
    let assistant_entry = snap.last_message_entry.clone().unwrap();

    // Rewind/branch explicitly onto that same assistant entry: `last_branch` changes, so the old
    // checkpoint for `read` and old wait for `exec` are invalidated automatically.
    s.branch(Some(assistant_entry)).await.unwrap();
    let susp2 = s
        .resume()
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_suspended()
        .unwrap();
    // `read` ran fresh on the new branch (count == 2) and `exec` got a fresh wait token.
    assert_eq!(read_runs.load(Ordering::SeqCst), 2);
    assert_ne!(susp2.data["token"], susp.data["token"]);
}

#[tokio::test]
async fn wrap_replays_before_policy_and_defers_started_until_after_policy() {
    use manifatura_core::{Hooks, hook};

    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let journal: Arc<dyn Journal> = Arc::new(MemoryJournal::new());
    let id = SessionId::from("s-wrap");

    let read_runs = Arc::new(AtomicUsize::new(0));
    let exec_runs = Arc::new(AtomicUsize::new(0));
    let policy_prompts = Arc::new(AtomicUsize::new(0));
    let allow_exec = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let build_agent = |journal: Arc<dyn Journal>,
                       read_runs: Arc<AtomicUsize>,
                       exec_runs: Arc<AtomicUsize>,
                       policy_prompts: Arc<AtomicUsize>,
                       allow_exec: Arc<std::sync::atomic::AtomicBool>| {
        let durable = Durable::new(journal);
        // Simulate an interactive policy / actions::Approvals hook.
        let policy_hooks = Hooks::new().on(move |e: hook::ToolCall, _cx| {
            let policy_prompts = policy_prompts.clone();
            let allow_exec = allow_exec.clone();
            async move {
                policy_prompts.fetch_add(1, Ordering::SeqCst);
                if e.call.name == "exec" && !allow_exec.load(Ordering::SeqCst) {
                    // Simulate process exiting / suspending before approving `exec`.
                    return hook::ToolDecision::Suspend {
                        kind: "ui.modal".into(),
                        data: json!({}),
                    };
                }
                hook::ToolDecision::Run(e)
            }
        });
        Agent::new("x")
            .tool(counting_tool("read", read_runs, "r1"))
            .tool(counting_tool("exec", exec_runs, "e1"))
            .hooks(durable.wrap(policy_hooks))
    };

    // Run 1: `read` passes policy and checkpoints; `exec` pauses inside policy BEFORE `Started`.
    let p1 = ScriptedProvider::new()
        .calls(&[("read", json!({})), ("exec", json!({}))])
        .text("all done");
    let rt1 = runtime(&p1, store.clone());
    let agent1 = build_agent(
        journal.clone(),
        read_runs.clone(),
        exec_runs.clone(),
        policy_prompts.clone(),
        allow_exec.clone(),
    );
    let s1 = rt1.session(&agent1, id.clone());
    let susp = s1
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_suspended()
        .unwrap();
    assert_eq!(susp.kind, "ui.modal");
    assert_eq!(read_runs.load(Ordering::SeqCst), 1);
    assert_eq!(exec_runs.load(Ordering::SeqCst), 0);
    assert_eq!(policy_prompts.load(Ordering::SeqCst), 2);

    // Critically, `exec` must NOT have a false `Started` marker in the journal.
    let snap = s1.inspect().await.unwrap();
    let key = BatchKey::new(
        id.clone(),
        snap.last_message_entry.unwrap(),
        snap.last_branch,
    );
    let batch = journal.load_batch(&key).await.unwrap();
    assert!(matches!(
        batch.get(&snap.unanswered_calls[0].id),
        Some(CallRecord::Completed { .. })
    ));
    assert!(!batch.contains_key(&snap.unanswered_calls[1].id));

    // Run 2: allow `exec` and resume. `read` replays BEFORE policy (policy_prompts increases by
    // only 1, for `exec`), and `exec` runs cleanly without falsely hitting crash recovery.
    allow_exec.store(true, Ordering::SeqCst);
    let reply = s1
        .resume()
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(reply.text, "all done");
    assert_eq!(read_runs.load(Ordering::SeqCst), 1);
    assert_eq!(exec_runs.load(Ordering::SeqCst), 1);
    assert_eq!(policy_prompts.load(Ordering::SeqCst), 3);
}
