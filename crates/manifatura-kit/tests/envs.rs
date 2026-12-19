//! Many sessions in one runtime, each in its own env, and subagents in their parent's.

use std::path::Path;

use manifatura_core::*;
use manifatura_kit::task::{Subagent, TASK_TOOL, Task};
use manifatura_testing::{MemoryEnv, ScriptedProvider};
use serde_json::{Value, json};

/// A tool that reads `notes.txt` in the session's env.
fn read() -> Tool {
    Tool::new("read", "Reads notes.txt.").run_json(
        json!({"type": "object"}),
        |_input: Value, cx: ToolCx| async move {
            let bytes = cx
                .env()
                .read(Path::new("notes.txt"))
                .await
                .map_err(|e| ToolError::msg(e.to_string()))?;
            Ok::<_, ToolError>(String::from_utf8_lossy(&bytes).into_owned())
        },
    )
}

/// An env whose `notes.txt` says `text`.
fn env(text: &str) -> MemoryEnv {
    MemoryEnv::new("/work").file("notes.txt", text)
}

/// The output of every tool result the model was sent, in order.
fn outputs(provider: &ScriptedProvider) -> Vec<String> {
    let last = provider.requests().last().cloned().unwrap();
    let mut out = Vec::new();
    for m in &last.messages {
        for c in &m.content {
            if let Content::ToolResult { output, .. } = c {
                out.push(output.clone());
            }
        }
    }
    out
}

/// Runs one turn of `agent` that calls `read` once.
async fn read_once(rt: &Runtime, provider: &ScriptedProvider, agent: &Agent, id: &str) -> String {
    let before = provider.requests().len();
    let session = rt.session(agent, SessionId::from(id));
    session.prompt("Read").await.unwrap().wait().await.unwrap();
    let requests = provider.requests();
    let last = &requests[requests.len() - 1];
    assert!(requests.len() > before);
    last.messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|c| match c {
            Content::ToolResult { output, .. } => Some(output.clone()),
            _ => None,
        })
        .unwrap()
}

#[tokio::test]
async fn sessions_in_one_runtime_each_work_in_their_own_env() {
    let provider = ScriptedProvider::new()
        .call("read", json!({}))
        .text("Read.")
        .call("read", json!({}))
        .text("Read.");
    let rt = Runtime::builder().provider(provider.clone()).build();
    let base = Agent::new("x").tool(read());
    let a = base.clone().env(env("task a"));
    let b = base.clone().env(env("task b"));
    assert_eq!(read_once(&rt, &provider, &a, "a").await, "task a");
    assert_eq!(read_once(&rt, &provider, &b, "b").await, "task b");
}

#[tokio::test]
async fn a_session_without_an_env_is_refused_not_given_the_host() {
    let provider = ScriptedProvider::new()
        .call("read", json!({}))
        .text("Could not.");
    let rt = Runtime::builder().provider(provider.clone()).build();
    let agent = Agent::new("x").tool(read());
    let session = rt.session(&agent, SessionId::from("s"));
    session.prompt("Read").await.unwrap().wait().await.unwrap();
    let history = session.history().await.unwrap();
    let refused = history
        .iter()
        .flat_map(|m| &m.content)
        .any(|c| matches!(c, Content::ToolResult { is_error: true, .. }));
    assert!(refused, "{:?}", outputs(&provider));
}

#[tokio::test]
async fn a_session_opened_again_keeps_its_first_agent_and_env() {
    let provider = ScriptedProvider::new()
        .call("read", json!({}))
        .text("Read.");
    let rt = Runtime::builder().provider(provider.clone()).build();
    let first = Agent::new("x").tool(read()).env(env("first"));
    let _open = rt.session(&first, SessionId::from("s"));
    let second = Agent::new("x").tool(read()).env(env("second"));
    assert_eq!(read_once(&rt, &provider, &second, "s").await, "first");
}

/// The parent reads, then starts `sub`, which reads once; what each read.
async fn parent_and_child(sub: Subagent) -> Vec<String> {
    let provider = ScriptedProvider::new()
        .call("read", json!({}))
        .call(TASK_TOOL, json!({"agent": sub.name(), "prompt": "Read"}))
        .call("read", json!({}))
        .text("Child read.")
        .text("Done.");
    let rt = Runtime::builder()
        .provider(provider.clone())
        .env(env("runtime"))
        .build();
    let agent = Agent::new("x")
        .tools([read(), Task::new([sub]).tool()])
        .env(env("parent"));
    let session = rt.session(&agent, SessionId::from("top"));
    session.prompt("Go").await.unwrap().wait().await.unwrap();
    let child = &provider.requests()[3];
    let read_by_child = child
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|c| match c {
            Content::ToolResult { output, .. } => Some(output.clone()),
            _ => None,
        })
        .unwrap();
    let history = session.history().await.unwrap();
    let read_by_parent = history
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|c| match c {
            Content::ToolResult { output, .. } => Some(output.clone()),
            _ => None,
        })
        .unwrap();
    vec![read_by_parent, read_by_child]
}

#[tokio::test]
async fn a_subagent_built_from_its_parent_works_in_its_parents_env() {
    let fork = Subagent::new("fork", "Forks.");
    assert_eq!(parent_and_child(fork).await, ["parent", "parent"]);

    let own_prompt =
        Subagent::new("reader", "Reads.").agent(|parent| parent.with_instructions("You read."));
    assert_eq!(parent_and_child(own_prompt).await, ["parent", "parent"]);
}

#[tokio::test]
async fn a_subagent_of_its_own_works_in_its_own_env_or_its_parents() {
    let worker = Agent::new("You work.").tool(read()).env(env("worktree"));
    let own = Subagent::new("worker", "Works.").agent(move |_| worker.clone());
    assert_eq!(parent_and_child(own).await, ["parent", "worktree"]);

    // Without an env of its own, it acts in its parent's, as any session another started does.
    let bare = Agent::new("You work.").tool(read());
    let own = Subagent::new("worker", "Works.").agent(move |_| bare.clone());
    assert_eq!(parent_and_child(own).await, ["parent", "parent"]);
}
