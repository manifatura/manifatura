//! A process that dies: a new one opens the same store and goes on from what was kept.

use std::sync::Arc;

use manifatura_core::*;
use manifatura_testing::{FailingStore, ScriptedProvider};
use serde_json::json;

/// A tool whose call writes two state keys, so its batch holds three entries.
fn remember() -> Tool {
    Tool::new("remember", "Remembers.").run_json(
        json!({"type": "object"}),
        |_, cx: ToolCx| async move {
            cx.set_state("a", 1);
            cx.set_state("b", 2);
            Ok("remembered")
        },
    )
}

#[tokio::test]
async fn a_session_reopened_after_a_partly_stored_batch_goes_on_from_what_was_kept() {
    let store = Arc::new(FailingStore::new(MemoryStore::new()));
    let agent = Agent::new("x").tool(remember());
    let id = SessionId::from("cut");
    {
        let p = ScriptedProvider::new().call("remember", json!({}));
        let rt = Runtime::builder()
            .provider(p)
            .store(store.clone())
            .model("m")
            .build();
        let s = rt.session(&agent, id.clone());
        s.set_label("cut").await.unwrap();
        // The tool's batch, its result and two state writes, keeps only the result: the
        // process dies there.
        store.fail_next_append(3, 1);
        assert!(s.prompt("go").await.unwrap().wait().await.is_err());
    }
    store.heal();

    let p = ScriptedProvider::new().text("went on");
    let rt = Runtime::builder()
        .provider(p.clone())
        .store(store.clone())
        .model("m")
        .build();
    let s = rt.session(&agent, id.clone());
    let history = s.history().await.unwrap();
    assert_eq!(history.last().unwrap().role, Role::Tool);
    // The state writes that weren't kept aren't there.
    assert_eq!(s.state::<i64>("a").await.unwrap(), None);

    let r = s
        .prompt("next")
        .await
        .unwrap()
        .wait()
        .await
        .unwrap()
        .into_reply()
        .unwrap();
    assert_eq!(r.text, "went on");
    let sent = &p.requests()[0].messages;
    let n = sent.len();
    assert_eq!(sent[n - 1].text(), "next");
    assert!(matches!(
        &sent[n - 2].content[0],
        Content::ToolResult { output, is_error: false, .. } if output == "remembered"
    ));
}
