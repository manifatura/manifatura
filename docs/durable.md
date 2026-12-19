# Durable execution

`manifatura-durable` makes turns survive a crash and long waits, such as hours for a person's approval, and never runs a call twice unasked. It is a journal for the `Actions` runner of [`manifatura-actions`](actions.md), so core and the session's `Store` stay as they are.

Enable it with the `durable` feature on `manifatura`, or depend on `manifatura-durable` directly.

## Two places, two jobs

- **The session's `Store`** keeps the conversation, append-only.
- **`Storage`** keeps the calls of the batch in flight: started, completed (with the call's state writes and custom records), failed, or waiting for an answer (`PendingWait`).

Each call is kept under its session, the entry of the assistant message that made it, and its id, with the tool and input it was recorded for: a different call under the same id is never replayed. A session keeps one batch: a call of a new batch drops the session's previous one, whose results the session has recorded by then. `Storage::clear_session` drops a session's last batch when nothing will follow.

`MemoryStorage` keeps it in memory; `FileStorage` in one file per session, written to a temporary file, `fsync`ed and renamed into place, with a version that a later format won't read. Other backends (SQLite, Postgres, Redis) implement `Storage` and check it with `manifatura_durable::testing::StorageChecks` (the `testing` feature).

## Composing it

`Durable` has two parts, each registered where it belongs, and each refuses to work without the other:

```rust
use std::sync::Arc;
use manifatura::actions::Actions;
use manifatura::durable::{CrashRecovery, Durable, DurableApprovals, FileStorage, Storage};
use manifatura::{Agent, Runtime, SessionId, TurnOutcome};
use serde_json::json;

let storage: Arc<dyn Storage> = Arc::new(FileStorage::open("./durable")?);
let approvals = DurableApprovals::new(storage.clone());
let durable = Durable::new(storage, |call| match call.name.as_str() {
    // Safe to run again after a crash; anything else waits for a person.
    "read" | "grep" | "glob" => CrashRecovery::Retry,
    _ => CrashRecovery::Suspend {
        kind: "interrupted".into(),
        data: json!({ "tool": call.name, "input": call.input }),
    },
});

let rt = Runtime::builder()
    .provider(provider)
    .runner(Actions::new(durable.clone()))   // the journal
    .hooks(durable.hooks())                            // unanswered calls go back through it
    .hooks(durable.gates([approvals.gate_by(|a| a.name == "exec_command", "approval")]))
    .build();

let session = rt.session(&Agent::new("Be helpful."), SessionId::from("job-1"));
if let TurnOutcome::Suspended(s) = session.prompt("Clean up the build").await?.wait().await? {
    // Later, from any process:
    approvals.allow(s.data["token"].as_str().unwrap()).await?;
    session.resume().await?.wait().await?;
}
```

- Without `durable.hooks()`, a call is suspended (`journal`) rather than run unrecorded, since unanswered calls would be interrupted after a restart.
- Without `Actions` keeping `durable` as its journal, `durable.hooks()` stops the turn (`no_durable_journal`).

With `manifatura-policy` or `actions::Approvals` too, register their hooks beside the gates, in any order: see [actions](actions.md#the-whole-composition).

## What happens on resume

| Kept for the call | What `Actions` does |
| --- | --- |
| nothing | Asks the `Authorize` hooks, then runs it. |
| `Completed`, `Failed` | Replays the outcome, its state writes and custom records; the tool doesn't run. |
| `Started`, no outcome | What `on_crash` says: `Retry` runs it again; `Deny` refuses it; `Suspend` waits for a person, who allows it, refuses it, or gives its result. |
| `Waiting` | The gate that waits suspends the turn again, with the same token. |
| `Answered` | Allowed: asked about again, and the gate allows it. Denied: fails `ToolFailure::Denied`. A result: answered with it, without running the tool. |
| another tool or input | Suspends the turn (`changed_call`). |
