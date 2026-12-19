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

## What runs again on resume

Resuming runs the turn on from the session's history. The journal keeps what each call did, not what hooks did, so the hooks around an unfinished batch run again:

| Hook point | On resume |
| --- | --- |
| `Input` | Doesn't run: there is no new input. |
| `SessionStart`, `TurnStart` | Run again. |
| `UnfinishedCalls` | `durable.hooks()` answers it, sending the calls back through `Actions`; the first answer that continues wins, so hooks after it aren't asked. |
| `ToolCall` | Runs again for every unfinished call, replayed or not. |
| `Authorize` | Only for a call that runs: one never started, one `on_crash` retries, one an answer allows. Not for a replayed one. |
| `ToolResult` | Runs again for every unfinished call, on the replayed outcome too. |
| `Step`, `Request`, `Response`, `StepEnd`, `TurnEnd` | The turn goes on to its next model call. |

A hook that does something outside the session, such as posting a message, does it again on resume. Such a hook decides for itself whether it already did: from what the session or the call's result says, or from a record of its own.

## Each promise and its test

| Promise | Tests |
| --- | --- |
| A call never started is asked about and run | `a_new_process_resumes_from_each_point_a_crash_can_stop_at` (`crates/manifatura/tests/composition.rs`) |
| A finished call is replayed with its state writes and custom records, never run again | `a_turn_survives_a_restart_and_replays_what_finished` (`crates/manifatura-durable/tests/durable.rs`), `a_new_process_resumes_from_each_point_a_crash_can_stop_at`, `a_resumed_batch_replays_its_finished_calls` (`crates/manifatura-actions/tests/actions.rs`) |
| A call started without an outcome does what `on_crash` says | `after_a_crash_a_side_effect_waits_and_a_safe_call_runs_again`, `on_crash_can_refuse_a_call_that_started`, `a_new_process_resumes_from_each_point_a_crash_can_stop_at` |
| A wait suspends again with the same token until answered, from any process | `a_turn_survives_a_restart_and_replays_what_finished` |
| An answer allows, refuses or gives the result | `a_turn_survives_a_restart_and_replays_what_finished`, `an_answer_can_refuse_a_call_or_give_its_result` |
| Another call under a recorded id is never replayed | `a_different_call_under_a_recorded_id_is_never_replayed` |
| A session keeps one batch, which survives a restart | `a_batch_is_kept_until_the_next_and_survives_a_restart_uncommitted` |
| A call isn't run unrecorded | `a_journal_error_suspends_rather_than_run_unrecorded`, `each_part_refuses_to_work_without_the_other`, `a_composition_missing_a_piece_refuses_to_run_calls` |
| What runs again on resume, as above | `which_hooks_run_again_on_resume` |
| `MemoryStorage` and `FileStorage` keep the `Storage` contract | `memory_and_file_storage_keep_the_storage_contract` (`StorageChecks`) |
