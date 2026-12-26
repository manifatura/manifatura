use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use manifatura_actions::{Actions, Authorization, Authorize, Question, Recorded, Request, ask};
use manifatura_core::{
    Agent, Content, Entry, Error, Hooks, MemoryStore, Message, RECORD_VERSION, Record, Role,
    Runtime, SessionId, Store, Tool, ToolCall, ToolCx, ToolResult, TurnOutcome, new_id,
};
use manifatura_durable::{
    BatchKey, CallEntry, CallRecord, Durable, DurableActions, DurableApprovals, FileStorage,
    MemoryStorage, Resume, Resuming, Storage, WaitDecision,
};
use manifatura_testing::ScriptedProvider;
use serde_json::{Value, json};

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

/// A runtime over `durable`, with `rules`.
fn runtime(
    p: &ScriptedProvider,
    store: Arc<dyn Store>,
    durable: &Durable,
    rules: Hooks,
) -> Runtime {
    Runtime::builder()
        .provider(p.clone())
        .store(store)
        .model("m")
        .runner(Actions::new().authorize(rules).durable(durable.clone()))
        .build()
}

/// Runs `safe` again after a crash, and suspends the rest as `"interrupted"`.
fn retry_only(
    safe: &'static [&'static str],
) -> impl Fn(Resuming) -> std::future::Ready<Resume> + Send + Sync {
    move |r| {
        std::future::ready(match safe.contains(&r.call.name.as_str()) {
            true => Resume::RunAgain,
            false => Resume::Suspend {
                kind: "interrupted".into(),
                data: json!({ "input": r.call.input }),
            },
        })
    }
}

fn counting_tool(name: &str, count: Arc<AtomicUsize>, out: &str) -> Tool {
    let out = out.to_string();
    Tool::new(name, "test tool").run_json(json!({"type": "object"}), move |_, _| {
        count.fetch_add(1, Ordering::SeqCst);
        let out = out.clone();
        async move { Ok(out) }
    })
}

fn last_results(p: &ScriptedProvider) -> Vec<(String, bool)> {
    let reqs = p.requests();
    let tool = reqs
        .last()
        .unwrap()
        .messages
        .iter()
        .rev()
        .find(|m| m.role == Role::Tool)
        .unwrap();
    tool.content
        .iter()
        .filter_map(|c| match c {
            Content::ToolResult {
                output, is_error, ..
            } => Some((output.clone(), *is_error)),
            _ => None,
        })
        .collect()
}

#[cfg(feature = "testing")]
#[tokio::test]
async fn memory_and_file_storage_keep_the_storage_contract() {
    use manifatura_durable::testing::StorageChecks;

    StorageChecks::new(|| async { Arc::new(MemoryStorage::new()) as Arc<dyn Storage> })
        .run()
        .await
        .assert_passed();

    let dirs = Arc::new(std::sync::Mutex::new(Vec::<TempDir>::new()));
    let keep = dirs.clone();
    StorageChecks::new(move || {
        let keep = keep.clone();
        async move {
            let tmp = TempDir::new("checks");
            let s = Arc::new(FileStorage::open(&tmp.0).unwrap()) as Arc<dyn Storage>;
            keep.lock().unwrap().push(tmp);
            s
        }
    })
    .run()
    .await
    .assert_passed();
}

#[tokio::test]
async fn a_turn_survives_a_restart_and_replays_what_finished() {
    let tmp = TempDir::new("restart");
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let id = SessionId::from("job-restart");
    let (reads, execs, tails) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    );
    let agent = {
        let reads = reads.clone();
        let read = Tool::new("read", "reads and sets state").run_json(
            json!({"type": "object"}),
            move |_, cx: ToolCx| {
                reads.fetch_add(1, Ordering::SeqCst);
                async move {
                    cx.set_state("read_done", true);
                    cx.custom("audit.read", json!({"ok": true}));
                    Ok("file-contents")
                }
            },
        );
        Agent::new("worker")
            .tool(read)
            .tool(counting_tool("exec", execs.clone(), "exec-ok"))
            .tool(counting_tool("tail", tails.clone(), "tail-ok"))
    };
    // One process: storage in `tmp`, approvals for `exec` kept there.
    let process = |p: &ScriptedProvider| {
        let storage: Arc<dyn Storage> = Arc::new(FileStorage::open(&tmp.0).unwrap());
        let approvals = DurableApprovals::new(storage.clone());
        let durable = Durable::new(storage, None, retry_only(&["read", "tail"]));
        (
            runtime(p, store.clone(), &durable, ask(["exec"])),
            approvals,
        )
    };

    // Process 1: [read, exec, tail]; `read` and `tail` finish, `exec` waits for approval.
    let p1 = ScriptedProvider::new().calls(&[
        ("read", json!({})),
        ("exec", json!({"cmd": "deploy"})),
        ("tail", json!({})),
    ]);
    let token = {
        let (rt, _) = process(&p1);
        let s = rt.session(&agent, id.clone());
        let susp = s.prompt("ship it").await.unwrap().wait().await.unwrap();
        let susp = susp.into_suspended().expect("suspended on exec");
        assert_eq!(susp.kind, "approval");
        assert_eq!(
            [
                reads.load(Ordering::SeqCst),
                execs.load(Ordering::SeqCst),
                tails.load(Ordering::SeqCst)
            ],
            [1, 0, 1]
        );
        // Resuming before an answer suspends again on the same wait, running nothing.
        let again = s.resume().await.unwrap().wait().await.unwrap();
        let again = again.into_suspended().expect("still suspended");
        assert_eq!(again.data["token"], susp.data["token"]);
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        susp.data["token"].as_str().unwrap().to_string()
    };

    // Process 2: the wait is found and answered from storage, and the session resumes.
    let p2 = ScriptedProvider::new().text("deployed cleanly");
    let (rt, approvals) = process(&p2);
    let pending = approvals.pending(None).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        (pending[0].token.as_str(), pending[0].tool.as_str()),
        (token.as_str(), "exec")
    );
    assert_eq!(approvals.allow(&token).await.unwrap().session, id);
    let s = rt.session(&agent, id.clone());
    let reply = s.resume().await.unwrap().wait().await.unwrap();
    assert_eq!(
        reply.into_reply().expect("replied").text,
        "deployed cleanly"
    );

    // `read` and `tail` were replayed, `exec` ran once.
    assert_eq!(
        [
            reads.load(Ordering::SeqCst),
            execs.load(Ordering::SeqCst),
            tails.load(Ordering::SeqCst)
        ],
        [1, 1, 1]
    );
    // `read`'s state write and custom record came back with the replay.
    assert_eq!(s.state::<bool>("read_done").await.unwrap(), Some(true));
    let entries = store.load(&id).await.unwrap();
    assert!(
        entries
            .iter()
            .any(|e| matches!(&e.record, Record::Custom { kind, .. } if kind == "audit.read"))
    );
    // The session's last batch stays until the app clears it.
    assert!(approvals.pending(None).await.unwrap().is_empty());
    FileStorage::open(&tmp.0)
        .unwrap()
        .clear_session(&id)
        .await
        .unwrap();
    assert_eq!(std::fs::read_dir(&tmp.0).unwrap().count(), 0);
}

#[tokio::test]
async fn an_answer_can_refuse_a_call_or_give_its_result() {
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let approvals = DurableApprovals::new(storage.clone());
    let durable = Durable::new(storage, None, retry_only(&[]));
    let runs = Arc::new(AtomicUsize::new(0));
    let agent = Agent::new("x").tool(counting_tool("danger", runs.clone(), "should-not-run"));

    let p = ScriptedProvider::new()
        .call("danger", json!({}))
        .text("understood");
    let rt = runtime(&p, Arc::new(MemoryStore::new()), &durable, ask(["danger"]));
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
    s.resume()
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();

    let p2 = ScriptedProvider::new()
        .call("danger", json!({}))
        .text("got it");
    let rt2 = runtime(&p2, Arc::new(MemoryStore::new()), &durable, ask(["danger"]));
    let s2 = rt2.session(&agent, SessionId::from("s-result"));
    let susp = s2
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
            susp.data["token"].as_str().unwrap(),
            ToolResult::ok("manual-override"),
        )
        .await
        .unwrap();
    s2.resume()
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();

    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert_eq!(last_results(&p2), [("manual-override".to_string(), false)]);
}

/// A session whose process stopped while `calls` were running, with each call marked started
/// in `storage`; gives the session's id.
async fn crashed_while_running(
    store: &Arc<dyn Store>,
    storage: &dyn Storage,
    calls: &[(&str, &str, Value)],
) -> SessionId {
    let id = SessionId::new();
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
            message: Message::user("bill the user"),
        },
    );
    let content = calls
        .iter()
        .map(|(id, name, input)| Content::ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            input: input.clone(),
        })
        .collect();
    let assistant = Entry::new(
        Some(user.id.clone()),
        Record::Message {
            message: Message::new(Role::Assistant, content),
        },
    );
    let key = BatchKey::new(id.clone(), &assistant.id);
    store.append(&id, &[header, user, assistant]).await.unwrap();
    for (call_id, name, input) in calls {
        let call = ToolCall {
            id: call_id.to_string(),
            name: name.to_string(),
            input: input.clone(),
        };
        storage
            .record_call(
                &key,
                &call.id,
                CallEntry::new(&call, CallRecord::Started, None, 1),
            )
            .await
            .unwrap();
    }
    id
}

#[tokio::test]
async fn after_a_crash_a_side_effect_waits_and_a_safe_call_runs_again() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let id = crashed_while_running(
        &store,
        storage.as_ref(),
        &[
            ("c-read", "read", json!({})),
            ("c-charge", "charge", json!({"amount": 50})),
        ],
    )
    .await;
    let (reads, charges) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let durable = Durable::new(storage.clone(), None, retry_only(&["read"]));
    let agent = Agent::new("x")
        .tool(counting_tool("read", reads.clone(), "ok-read"))
        .tool(counting_tool("charge", charges.clone(), "charged"));
    let p = ScriptedProvider::new().text("handled safely");
    let s = runtime(&p, store, &durable, Hooks::new()).session(&agent, id);

    // `read` runs again; `charge` waits for someone to say, rather than charge twice.
    let susp = s.resume().await.unwrap().wait().await.unwrap();
    let susp = susp.into_suspended().expect("charge waits");
    assert_eq!(susp.kind, "interrupted");
    assert_eq!(
        [reads.load(Ordering::SeqCst), charges.load(Ordering::SeqCst)],
        [1, 0]
    );

    // It was billed already: refused, and `read` is replayed.
    DurableApprovals::new(storage)
        .deny(susp.data["token"].as_str().unwrap(), "already billed")
        .await
        .unwrap();
    let reply = s.resume().await.unwrap().wait().await.unwrap();
    assert_eq!(reply.into_reply().unwrap().text, "handled safely");
    assert_eq!(
        [reads.load(Ordering::SeqCst), charges.load(Ordering::SeqCst)],
        [1, 0]
    );
}

#[tokio::test]
async fn on_resume_can_refuse_a_call_that_started() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let storage = MemoryStorage::new();
    let id = crashed_while_running(&store, &storage, &[("c1", "exec", json!({}))]).await;
    let runs = Arc::new(AtomicUsize::new(0));
    let durable = Durable::new(Arc::new(storage), None, |r| async move {
        Resume::Deny(format!("crash-denied {}", r.call.name))
    });
    let agent = Agent::new("x")
        .tool(counting_tool("exec", runs.clone(), "ran"))
        .on(|mut e: manifatura_core::hook::ToolResult, _| async move {
            if let Err(manifatura_core::ToolFailure::Denied { reason }) = &e.result {
                e.result = Ok(ToolResult::error(reason.clone()));
            }
            e
        });
    let p = ScriptedProvider::new().text("ok");
    let s = runtime(&p, store, &durable, Hooks::new()).session(&agent, id);
    s.resume()
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert_eq!(last_results(&p), [("crash-denied exec".to_string(), true)]);
}

#[tokio::test]
async fn on_resume_can_answer_a_started_call_with_what_it_finds() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let storage = Arc::new(MemoryStorage::new());
    let calls = [
        ("c1", "open_pr", json!({ "branch": "fix" })),
        ("c2", "open_pr", json!({ "branch": "docs" })),
    ];
    let id = crashed_while_running(&store, storage.as_ref(), &calls).await;
    let key = BatchKey::new(id.clone(), &store.load(&id).await.unwrap()[2].id);
    // As if asking the forge for a PR from each call's branch.
    let durable = Durable::new(storage.clone(), Some("v2".into()), |r| async move {
        tokio::task::yield_now().await;
        let mut found = match r.call.input["branch"].as_str() {
            Some("fix") => Recorded::new(Ok(ToolResult::ok("PR #42"))),
            _ => Recorded::new(Ok(ToolResult::ok("no PR from docs"))),
        };
        found.custom = vec![("linked".into(), json!({ "call": r.key.call }))];
        Resume::Answer(found)
    });
    let runs = Arc::new(AtomicUsize::new(0));
    let agent = Agent::new("x").tool(counting_tool("open_pr", runs.clone(), "opened"));
    let p = ScriptedProvider::new().text("ok");
    let s = runtime(&p, store.clone(), &durable, Hooks::new()).session(&agent, id.clone());
    s.resume().await.unwrap().wait().await.unwrap();

    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert_eq!(
        last_results(&p),
        [
            ("PR #42".to_string(), false),
            ("no PR from docs".to_string(), false)
        ]
    );
    // Kept as the call's outcome under this code, so a later resume replays it.
    let kept = storage.load_batch(&key).await.unwrap();
    assert_eq!(kept["c1"].code.as_deref(), Some("v2"));
    assert!(matches!(
        &kept["c1"].record,
        CallRecord::Completed { result, .. } if result.output == "PR #42"
    ));
    // Its custom records are the session's, as for a call that ran.
    let linked = store
        .load(&id)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| matches!(&e.record, Record::Custom { kind, .. } if kind == "linked"))
        .count();
    assert_eq!(linked, 2);
}

#[tokio::test]
async fn an_answer_replaces_what_other_code_kept() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let storage = MemoryStorage::new();
    let id = finished_under(&store, &storage, "v0").await;
    let key = BatchKey::new(id.clone(), &store.load(&id).await.unwrap()[2].id);
    let storage = Arc::new(storage);
    let durable = Durable::new(storage.clone(), Some("v1".into()), |_| async {
        Resume::Answer(Recorded::new(Ok(ToolResult::ok("paid, as the bank says"))))
    });
    let runs = Arc::new(AtomicUsize::new(0));
    let agent = Agent::new("x").tool(counting_tool("pay", runs.clone(), "paid again"));
    let p = ScriptedProvider::new().text("ok");
    let s = runtime(&p, store, &durable, Hooks::new()).session(&agent, id);
    s.resume().await.unwrap().wait().await.unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert_eq!(
        last_results(&p),
        [("paid, as the bank says".to_string(), false)]
    );
    assert_eq!(
        storage.load_batch(&key).await.unwrap()["c1"]
            .code
            .as_deref(),
        Some("v1")
    );
}

#[tokio::test]
async fn a_different_call_under_a_recorded_id_is_never_replayed() {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let storage = MemoryStorage::new();
    // The record is for other input than the session's call.
    let id = crashed_while_running(&store, &storage, &[("c1", "pay", json!({"to": "a"}))]).await;
    let entries = store.load(&id).await.unwrap();
    let key = BatchKey::new(id.clone(), &entries[2].id);
    let recorded = ToolCall {
        id: "c1".into(),
        name: "pay".into(),
        input: json!({"to": "b"}),
    };
    let done = CallRecord::Completed {
        result: ToolResult::ok("paid b"),
        state_writes: vec![],
        custom: vec![],
    };
    storage
        .record_call(&key, &recorded.id, CallEntry::new(&recorded, done, None, 1))
        .await
        .unwrap();

    let runs = Arc::new(AtomicUsize::new(0));
    let durable = Durable::new(Arc::new(storage), None, retry_only(&[]));
    let agent = Agent::new("x").tool(counting_tool("pay", runs.clone(), "paid"));
    let p = ScriptedProvider::new().text("ok");
    let s = runtime(&p, store, &durable, Hooks::new()).session(&agent, id);
    let susp = s.resume().await.unwrap().wait().await.unwrap();
    assert_eq!(
        susp.into_suspended().expect("suspended").kind,
        "changed_call"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn each_part_refuses_to_work_without_the_other() {
    let durable = Durable::new(Arc::new(MemoryStorage::new()), None, retry_only(&[]));
    let agent = Agent::new("x").tool(counting_tool("t", Arc::default(), "ran"));

    // Durable's hooks with a runner keeping another journal: the turn stops.
    let p = ScriptedProvider::new().call("t", json!({})).text("ok");
    let rt = Runtime::builder()
        .provider(p.clone())
        .runner(Actions::new())
        .hooks(durable.hooks())
        .build();
    let err = rt
        .session(&agent, SessionId::new())
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await;
    assert!(
        matches!(&err, Err(Error::Stopped(s)) if s.kind == "no_durable_journal"),
        "{err:?}"
    );

    // Durable as the journal brings its hooks: nothing is left to forget.
    let p = ScriptedProvider::new().call("t", json!({})).text("ok");
    let rt = Runtime::builder()
        .provider(p.clone())
        .runner(Actions::new().journal(durable.clone()))
        .build();
    let outcome = rt
        .session(&agent, SessionId::new())
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await;
    assert_eq!(outcome.unwrap().into_reply().expect("replied").text, "ok");
}

/// A session whose call `c1` to `pay` finished under `code`, with its result kept and not yet
/// committed to the session.
async fn finished_under(store: &Arc<dyn Store>, storage: &MemoryStorage, code: &str) -> SessionId {
    let id = crashed_while_running(store, storage, &[("c1", "pay", json!({}))]).await;
    let entries = store.load(&id).await.unwrap();
    let key = BatchKey::new(id.clone(), &entries[2].id);
    let call = ToolCall {
        id: "c1".into(),
        name: "pay".into(),
        input: json!({}),
    };
    let done = CallRecord::Completed {
        result: ToolResult::ok("paid"),
        state_writes: vec![],
        custom: vec![],
    };
    let entry = CallEntry::new(&call, done, Some(code.into()), 1);
    storage.record_call(&key, "c1", entry).await.unwrap();
    id
}

#[tokio::test]
async fn a_call_finished_under_other_code_is_decided_by_on_resume() {
    for (recorded_by, asked, runs_after) in [("v1", false, 0), ("v0", true, 1)] {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let storage = MemoryStorage::new();
        let id = finished_under(&store, &storage, recorded_by).await;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s2 = seen.clone();
        let durable = Durable::new(Arc::new(storage), Some("v1".into()), move |r| {
            s2.lock().unwrap().push((r.finished, r.code, r.starts));
            async { Resume::RunAgain }
        });
        let runs = Arc::new(AtomicUsize::new(0));
        let agent = Agent::new("x").tool(counting_tool("pay", runs.clone(), "paid again"));
        let p = ScriptedProvider::new().text("ok");
        let s = runtime(&p, store, &durable, Hooks::new()).session(&agent, id);
        s.resume().await.unwrap().wait().await.unwrap();
        // The same code replays without asking; other code is asked about, and runs again.
        let expected = if asked {
            vec![(true, Some(recorded_by.to_owned()), 1)]
        } else {
            vec![]
        };
        assert_eq!(*seen.lock().unwrap(), expected, "{recorded_by}");
        assert_eq!(runs.load(Ordering::SeqCst), runs_after, "{recorded_by}");
    }
}

#[tokio::test]
async fn each_start_of_a_call_is_counted_across_processes() {
    // Run it again once; a call that keeps bringing the process down is refused.
    let on_resume = |seen: Arc<Mutex<Vec<u32>>>| {
        move |r: Resuming| {
            seen.lock().unwrap().push(r.starts);
            std::future::ready(match r.starts {
                1 => Resume::RunAgain,
                _ => Resume::Deny("it keeps crashing".into()),
            })
        }
    };
    let seen = Arc::new(Mutex::new(Vec::new()));

    // Started once before the crash: run again, and counted as started twice.
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let storage = Arc::new(MemoryStorage::new());
    let id = crashed_while_running(&store, storage.as_ref(), &[("c1", "pay", json!({}))]).await;
    let key = BatchKey::new(id.clone(), &store.load(&id).await.unwrap()[2].id);
    let durable = Durable::new(storage.clone(), None, on_resume(seen.clone()));
    let runs = Arc::new(AtomicUsize::new(0));
    let agent = Agent::new("x").tool(counting_tool("pay", runs.clone(), "paid"));
    let p = ScriptedProvider::new().text("ok");
    let s = runtime(&p, store, &durable, Hooks::new()).session(&agent, id);
    s.resume().await.unwrap().wait().await.unwrap();
    assert_eq!(storage.load_batch(&key).await.unwrap()["c1"].starts, 2);
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    // What the storage keeps when that second run crashed too: refused, not run.
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let storage = Arc::new(MemoryStorage::new());
    let id = crashed_while_running(&store, storage.as_ref(), &[("c1", "pay", json!({}))]).await;
    let key = BatchKey::new(id.clone(), &store.load(&id).await.unwrap()[2].id);
    let call = ToolCall {
        id: "c1".into(),
        name: "pay".into(),
        input: json!({}),
    };
    let twice = CallEntry::new(&call, CallRecord::Started, None, 2);
    storage.record_call(&key, "c1", twice).await.unwrap();
    let durable = Durable::new(storage.clone(), None, on_resume(seen.clone()));
    let p = ScriptedProvider::new().text("ok");
    let s = runtime(&p, store, &durable, Hooks::new()).session(&agent, id);
    s.resume().await.unwrap().wait().await.unwrap();
    assert_eq!(*seen.lock().unwrap(), [1, 2]);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

/// Two processes on one directory answering two waits of one session at once: each answer is
/// kept. With a lock only inside each process, one of the two rewrites lost the other's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_file_storages_answering_at_once_lose_nothing() {
    let tmp = TempDir::new("two-processes");
    let (a, b) = (
        FileStorage::open(&tmp.0).unwrap(),
        FileStorage::open(&tmp.0).unwrap(),
    );
    let session = SessionId::from("job-two");
    for round in 0..100 {
        let key = BatchKey::new(session.clone(), format!("m{round}"));
        for call_id in ["c1", "c2"] {
            let call = ToolCall {
                id: call_id.to_string(),
                name: "exec".to_string(),
                input: json!({}),
            };
            let waiting = CallRecord::Waiting {
                token: format!("{call_id}-{round}"),
                kind: "approval".to_string(),
                data: json!({}),
            };
            a.record_call(&key, call_id, CallEntry::new(&call, waiting, None, 0))
                .await
                .unwrap();
        }
        let (t1, t2) = (format!("c1-{round}"), format!("c2-{round}"));
        let (one, two) = tokio::join!(
            a.answer_wait(&t1, WaitDecision::Allow),
            b.answer_wait(&t2, WaitDecision::Allow),
        );
        one.unwrap();
        two.unwrap();
        let left = a.list_waiting(Some(&session)).await.unwrap();
        assert!(
            left.is_empty(),
            "round {round}: an answer was lost: {left:?}"
        );
    }
    // Clearing the session takes its lock file with it.
    let lock = tmp.0.join(".job-two.lock");
    assert!(lock.exists());
    b.clear_session(&session).await.unwrap();
    assert!(!lock.exists());
}

// Several rules.

/// One session over the same store and storage, each `process` a new runtime with its own
/// rules.
struct Deploys {
    store: Arc<dyn Store>,
    storage: Arc<dyn Storage>,
    id: SessionId,
    runs: Arc<AtomicUsize>,
}

impl Deploys {
    fn new() -> Self {
        Self {
            store: Arc::new(MemoryStore::new()),
            storage: Arc::new(MemoryStorage::new()),
            id: SessionId::from("deploys"),
            runs: Arc::default(),
        }
    }

    fn approvals(&self) -> DurableApprovals {
        DurableApprovals::new(self.storage.clone())
    }

    async fn allow(&self, s: &manifatura_core::Suspended) {
        let token = s.data["token"].as_str().unwrap();
        self.approvals().allow(token).await.unwrap();
    }

    /// Prompts or resumes in a new process, where a started call does what `on_resume` says.
    async fn process(
        &self,
        p: ScriptedProvider,
        prompt: Option<&str>,
        on_resume: Resume,
        rules: Vec<Hooks>,
    ) -> (TurnOutcome, Vec<(String, bool)>) {
        let durable = Durable::new(self.storage.clone(), None, move |_| {
            std::future::ready(on_resume.clone())
        });
        let rules = rules.into_iter().fold(Hooks::new(), Hooks::and);
        let rt = runtime(&p, self.store.clone(), &durable, rules);
        let agent = Agent::new("w").tool(counting_tool("deploy", self.runs.clone(), "deployed"));
        let s = rt.session(&agent, self.id.clone());
        let turn = match prompt {
            Some(text) => s.prompt(text).await.unwrap(),
            None => s.resume().await.unwrap(),
        };
        let outcome = turn.wait().await.unwrap();
        let results = match &outcome {
            TurnOutcome::Replied(_) => last_results(&p),
            _ => Vec::new(),
        };
        (outcome, results)
    }

    async fn start(&self, rules: Vec<Hooks>) -> TurnOutcome {
        let p = ScriptedProvider::new()
            .call("deploy", json!({}))
            .text("done");
        self.process(p, Some("ship"), Resume::Replay, rules).await.0
    }

    async fn resume(
        &self,
        on_resume: Resume,
        rules: Vec<Hooks>,
    ) -> (TurnOutcome, Vec<(String, bool)>) {
        let p = ScriptedProvider::new().text("done");
        self.process(p, None, on_resume, rules).await
    }

    fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }

    /// Keeps the session's one call as a crash while it ran would.
    async fn crash_running(&self) {
        let (key, call) = self.call().await;
        let mut entry = self.storage.load_batch(&key).await.unwrap()[&call].clone();
        entry.record = CallRecord::Started;
        entry.starts += 1;
        entry.asked.clear();
        // What it waited for was allowed, or it wouldn't have started.
        entry.approved = std::mem::take(&mut entry.shown);
        self.storage.record_call(&key, &call, entry).await.unwrap();
    }

    async fn call(&self) -> (BatchKey, String) {
        let entries = self.store.load(&self.id).await.unwrap();
        let message = entries
            .iter()
            .rev()
            .find(|e| matches!(&e.record, Record::Message { message, .. } if message.role == Role::Assistant))
            .unwrap();
        let key = BatchKey::new(self.id.clone(), message.id.clone());
        let calls = self.storage.load_batch(&key).await.unwrap();
        (key, calls.keys().next().unwrap().clone())
    }
}

fn interrupted() -> Resume {
    Resume::suspend("interrupted")
}

/// Asks about every call, as an approval of its own `kind`.
fn wait_for(kind: &'static str) -> Hooks {
    Hooks::new().on(move |e: Authorize, cx| async move {
        Authorization::ask(Question::new(Request::from_hook(&cx, e.action)).kind(kind))
    })
}

fn deny() -> Hooks {
    Hooks::new().on(|_: Authorize, _| async { Authorization::Deny("frozen".into()) })
}

#[tokio::test]
async fn each_kind_of_wait_needs_its_own_answer() {
    let d = Deploys::new();
    let rules = || vec![wait_for("team"), wait_for("production")];
    let team = d.start(rules()).await.into_suspended().unwrap();
    assert_eq!(team.kind, "team");
    d.allow(&team).await;

    let (out, _) = d.resume(Resume::Replay, rules()).await;
    let production = out.into_suspended().expect("waits for the second kind");
    assert_eq!((production.kind.as_str(), d.runs()), ("production", 0));
    assert_ne!(production.data["token"], team.data["token"]);
    d.allow(&production).await;

    let (_, results) = d.resume(Resume::Replay, rules()).await;
    assert_eq!(results, [("deployed".to_string(), false)]);
    assert_eq!(d.runs(), 1);
}

#[tokio::test]
async fn a_denial_wins_over_an_answer() {
    // From the start: nobody is asked about a call another rule refuses.
    let d = Deploys::new();
    let out = d.start(vec![wait_for("team"), deny()]).await;
    assert!(matches!(out, TurnOutcome::Replied(_)), "{out:?}");
    assert!(d.approvals().pending(None).await.unwrap().is_empty());
    assert_eq!(d.runs(), 0);

    // A rule that started to refuse while the call waited.
    let d = Deploys::new();
    let team = d.start(vec![wait_for("team")]).await;
    d.allow(&team.into_suspended().unwrap()).await;
    let (out, results) = d
        .resume(Resume::Replay, vec![wait_for("team"), deny()])
        .await;
    assert!(matches!(out, TurnOutcome::Replied(_)), "{out:?}");
    assert!(results[0].1, "{results:?}");
    assert_eq!(d.runs(), 0);
}

#[tokio::test]
async fn an_answer_holds_for_one_start() {
    let d = Deploys::new();
    let rules = || vec![wait_for("team")];
    let first = d.start(rules()).await.into_suspended().unwrap();
    d.allow(&first).await;
    d.crash_running().await;

    let (out, _) = d.resume(Resume::RunAgain, rules()).await;
    let again = out.into_suspended().expect("asked again");
    assert_eq!((again.kind.as_str(), d.runs()), ("team", 0));
    assert_ne!(again.data["token"], first.data["token"]);
    d.allow(&again).await;
    d.resume(Resume::RunAgain, rules()).await;
    assert_eq!(d.runs(), 1);
}

#[tokio::test]
async fn allowing_an_interrupted_call_covers_its_rules() {
    for denied in [false, true] {
        let d = Deploys::new();
        let rules = || vec![wait_for("team"), wait_for("production")];
        let team = d.start(rules()).await.into_suspended().unwrap();
        d.allow(&team).await;
        // Both were shown by the time it started.
        d.resume(Resume::Replay, rules()).await;
        d.crash_running().await;

        let (out, _) = d.resume(interrupted(), rules()).await;
        let wait = out.into_suspended().unwrap();
        assert_eq!(wait.kind, "interrupted");
        d.allow(&wait).await;

        let mut rules = rules();
        if denied {
            rules.push(deny());
        }
        let (out, _) = d.resume(interrupted(), rules).await;
        assert!(matches!(out, TurnOutcome::Replied(_)), "{out:?}");
        assert_eq!(d.runs(), usize::from(!denied));
    }
}

#[tokio::test]
async fn an_unanswered_wait_never_runs_the_call() {
    let d = Deploys::new();
    d.start(vec![wait_for("team")]).await;
    d.crash_running().await;

    // Nothing asks now: the wait is `on_resume`'s alone.
    let mut tokens = Vec::new();
    for _ in 0..3 {
        let (out, _) = d.resume(interrupted(), Vec::new()).await;
        let wait = out.into_suspended().expect("still waits");
        assert_eq!((wait.kind.as_str(), d.runs()), ("interrupted", 0));
        tokens.push(wait.data["token"].clone());
    }
    assert_eq!(tokens[0], tokens[1]);
    assert_eq!(tokens[1], tokens[2]);
}

#[test]
fn an_entry_kept_before_asked_still_reads() {
    let old = json!({
        "tool": "deploy",
        "input": {},
        "record": { "state": "answered", "token": "t", "decision": { "decision": "allow" } },
        "starts": 1,
    });
    let entry: CallEntry = serde_json::from_value(old.clone()).unwrap();
    assert!(entry.asked.is_empty());
    // With nothing asked, it is written as it was.
    assert_eq!(serde_json::to_value(&entry).unwrap(), old);
}

/// An answer kept by a version that didn't keep the question holds for nothing: asked again.
#[tokio::test]
async fn an_answer_kept_without_its_question_is_asked_again() {
    let d = Deploys::new();
    let rules = || vec![wait_for("team")];
    let first = d.start(rules()).await.into_suspended().unwrap();
    d.allow(&first).await;
    let (key, call) = d.call().await;
    let entry = &d.storage.load_batch(&key).await.unwrap()[&call];
    // As 0.14.1 wrote it.
    let mut old = serde_json::to_value(entry).unwrap();
    old.as_object_mut().unwrap().remove("shown").unwrap();
    let old: CallEntry = serde_json::from_value(old).unwrap();
    d.storage.record_call(&key, &call, old).await.unwrap();

    let (out, _) = d.resume(Resume::Replay, rules()).await;
    let again = out.into_suspended().expect("asked again");
    assert_eq!((again.kind.as_str(), d.runs()), ("team", 0));
    d.allow(&again).await;
    d.resume(Resume::Replay, rules()).await;
    assert_eq!(d.runs(), 1);
}

/// The session's own store is gone, as when it was in memory: the turn stops rather than reply
/// with nothing, and the answer is still there for a process that has the session.
#[tokio::test]
async fn resuming_without_the_sessions_history_stops() {
    let d = Deploys::new();
    let wait = d.start(vec![wait_for("team")]).await;
    d.allow(&wait.into_suspended().unwrap()).await;

    let durable = Durable::from(d.storage.clone());
    let p = ScriptedProvider::new().text("hi");
    let rt = runtime(&p, Arc::new(MemoryStore::new()), &durable, Hooks::new());
    let s = rt.session(&Agent::new("w"), d.id.clone());
    let err = s.resume().await.unwrap().wait().await.unwrap_err();
    assert!(
        matches!(&err, Error::Stopped(s) if s.kind == "no_history"),
        "{err:?}"
    );

    d.resume(Resume::Replay, vec![wait_for("team")]).await;
    assert_eq!(d.runs(), 1);
    // A first prompt isn't a resume.
    let s = rt.session(&Agent::new("w"), SessionId::from("new"));
    s.prompt("hi").await.unwrap().wait().await.unwrap();
}
