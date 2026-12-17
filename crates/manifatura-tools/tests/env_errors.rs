//! An env that fails: each failure reaches the model as the tool's error result, and the turn
//! goes on.

use std::io::ErrorKind as Io;

use manifatura_core::*;
use manifatura_testing::{EnvOp, MemoryEnv, ScriptedProvider};
use manifatura_tools::exec::Exec;
use manifatura_tools::{apply_patch, read};
use serde_json::json;

#[tokio::test]
async fn a_read_a_write_and_a_command_that_fail_are_error_results_and_the_turn_goes_on() {
    let env = MemoryEnv::new("/w")
        .file("secret.txt", "s")
        .file("a.txt", "a\n")
        .fail(EnvOp::Read, "secret.txt", Io::PermissionDenied)
        .fail(EnvOp::Write, "a.txt", Io::StorageFull);
    let p = ScriptedProvider::new()
        .call("read", json!({"path": "secret.txt"}))
        .call(
            "apply_patch",
            json!({"input": "*** Begin Patch\n*** Update File: a.txt\n@@\n-a\n+b\n*** End Patch"}),
        )
        .call("exec_command", json!({"cmd": "ls"}))
        .text("done");
    let exec = Exec::new();
    let mut tools = vec![read(), apply_patch()];
    tools.extend(exec.tools());
    let agent = Agent::new("test").tools(tools).hooks(exec.hooks());
    let rt = Runtime::builder()
        .provider(p.clone())
        .env(env.clone())
        .model("m")
        .build();
    let session = rt.session(&agent, SessionId::from("s"));
    let reply = session
        .prompt("go")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(reply.text, "done");

    let results: Vec<(bool, String)> = session
        .history()
        .await
        .unwrap()
        .iter()
        .flat_map(|m| m.content.clone())
        .filter_map(|c| match c {
            Content::ToolResult {
                is_error, output, ..
            } => Some((is_error, output)),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 3, "{results:?}");
    for (is_error, output) in &results {
        assert!(is_error, "{output}");
    }
    assert!(
        results[0].1.contains("failed on purpose"),
        "{}",
        results[0].1
    );
    assert!(
        results[1].1.contains("failed on purpose"),
        "{}",
        results[1].1
    );
    assert!(results[2].1.contains("no commands"), "{}", results[2].1);
    // The failed write changed nothing.
    assert_eq!(env.read_text("a.txt").as_deref(), Some("a\n"));
}
