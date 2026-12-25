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
use manifatura::durable::{Resume, Durable, DurableApprovals, FileStorage, Storage};
use manifatura::{Agent, Runtime, SessionId, TurnOutcome};
use serde_json::json;

let storage: Arc<dyn Storage> = Arc::new(FileStorage::open("./durable")?);
let approvals = DurableApprovals::new(storage.clone());
let durable = Durable::new(storage, None, |r| async move {
    match r.call.name.as_str() {
        // Safe to run again after a crash; anything else waits for a person.
        "read" | "grep" | "glob" => Resume::RunAgain,
        _ => Resume::Suspend {
            kind: "interrupted".into(),
            data: json!({ "tool": r.call.name, "input": r.call.input }),
        },
    }
});

let rt = Runtime::builder()
    .provider(provider)
    .runner(Actions::new().journal(durable.clone()))   // the journal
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

### Gates decide tool calls only

A gate isn't asked about what a tool asks to authorize while it runs (`actions::authorize`), such as `web_fetch` following a redirect to another host: a tool can't pause halfway for an answer that may come tomorrow. With no other hook answering [`Authorize`](actions.md#authorize), those actions are allowed.

`Policy::hooks` answers them, so an app that registers it beside its gates is covered. An app whose gate calls `Policy::decide` itself, to keep every question in `Storage`, needs a hook for the rest, or a `deny` rule for a host won't stop a redirect to it:

```rust
use manifatura::actions::{Authorization, Authorize};
use manifatura::policy::{Context, Effect};

let agent = agent
    .hooks(durable.gates([policy_gate(policy.clone())]))   // your gate, on `Policy::decide`
    .on(move |e: Authorize, cx| {
        let policy = policy.clone();
        async move {
            if e.action.is_call() {
                return Authorization::Allow;   // the gate decides calls
            }
            let context = Context::new(cx.session_id()).agent(cx.agent_name());
            match policy.decide(&e.action, context).effect {
                Effect::Allow => Authorization::Allow,
                Effect::Deny => Authorization::Deny("a rule denies it".into()),
                Effect::Ask => Authorization::Deny("nobody can be asked while a tool runs".into()),
            }
        }
    });
```

## Several gates

Every gate is asked about a call, before anything waits and again once a wait is allowed:

- **A denial wins,** whatever the other gates say and whatever was allowed: a rule that starts to deny while a call waits refuses it.
- **An answer allows one kind of wait.** A gate that suspends for another kind waits for an answer of its own, with a new token. The call runs once every kind asked for was allowed. Gates that wait for the same kind share one answer.
- **It holds for one start.** A call that was allowed, started and crashed is asked about again if `on_resume` runs it again.
- **Allowing a call `on_resume` suspended** says to run it, so gates don't ask about it again. They can still deny it.

```rust
// Needs both, one after the other.
durable.gates([
    approvals.gate_by(|a| a.name == "deploy", "team"),
    approvals.gate_by(|a| a.input["target"] == "production", "production"),
])
```

## What happens on resume

| Kept for the call | What `Actions` does |
| --- | --- |
| nothing | Asks the `Authorize` hooks, then runs it. |
| `Completed`, `Failed` under the same code, or with no `code` given | Replays the outcome, its state writes and custom records; the tool doesn't run. |
| `Started`, no outcome | What `on_resume` says: `RunAgain` asks about it and runs it again; `Replay` answers `ToolFailure::Interrupted`; `Deny` refuses it; `Suspend` waits for a person, who allows it, refuses it, or gives its result; `Answer` gives the outcome the app found out, kept as the call's and replayed from then on. |
| `Completed`, `Failed` under other code | When `Durable::new` was given a `code` and the call was kept under another: what `on_resume` says, as above, with `Replay` answering the kept outcome. |
| `Waiting` | Suspends the turn again, with the same token, whether a gate or `on_resume` asked. |
| `Answered` | Allowed: asked about again, as [several gates](#several-gates) says. Denied: fails `ToolFailure::Denied`. A result: answered with it, without running the tool. |
| another tool or input | Suspends the turn (`changed_call`). |

`on_resume` gets a `Resuming`: the call and its `key` (session, batch and call id), whether its outcome is kept, the `code` that recorded it, and `starts`, how many times it started across processes. Give `Durable::new` a `code`, such as the app's version, to be asked about calls a deploy left finished under other code; with `None`, those are replayed. `starts` tells a call that brings the process down each time it runs, which the app can stop running again:

```rust
let durable = Durable::new(storage, Some(env!("CARGO_PKG_VERSION").into()), |r| async move {
    match r.call.name.as_str() {
        _ if r.finished => Resume::Replay,
        "read" | "grep" if r.starts < 3 => Resume::RunAgain,
        _ => Resume::Suspend { kind: "interrupted".into(), data: json!({ "tool": r.call.name }) },
    }
});
```

### Finding out what a call did

A call that started and has no outcome may have taken effect: the process asked for a pull request and stopped before the answer. Running it again may open a second one; answering `Interrupted` leaves the model to guess. `on_resume` is async, so it can ask the system the call wrote to, and answer with what it finds:

```rust
let durable = Durable::new(storage, Some(VERSION.into()), move |r| {
    let forge = forge.clone();
    async move {
        if r.finished || r.call.name != "open_pr" {
            return Resume::Replay;
        }
        match timeout(Duration::from_secs(10), forge.pr_from_branch(&r.call.input)).await {
            // It took effect: its result is the pull request.
            Ok(Ok(Some(pr))) => Resume::Answer(Recorded::new(Ok(ToolResult::ok(pr.url)))),
            // It didn't: opening it is safe.
            Ok(Ok(None)) => Resume::RunAgain,
            // No way to tell: a person decides.
            _ => Resume::Suspend { kind: "unknown_outcome".into(), data: json!({ "tool": r.call.name }) },
        }
    }
});
```

- `Answer` is kept as the call's outcome under this code, with the state writes and custom records it carries, and replayed from then on; the tool doesn't run.
- The lookup and its clients are the app's, and so is how long it may take. An aborted turn stops it; the call stays started, and the next resume asks again.
- A tool can make the lookup exact by marking what it makes with its `key`, such as the session and call id in a pull request's body, so the lookup searches for that mark rather than guessing from the input.
- When the lookup has to run elsewhere or wait long, suspend instead: the app's own worker finds the wait with `pending_waits`, answers it with `WaitDecision::Result`, and resumes the session.

## What runs again on resume

Resuming runs the turn on from the session's history. The journal keeps what each call did, not what hooks did, so the hooks around an unfinished batch run again:

| Hook point | On resume |
| --- | --- |
| `Input` | Doesn't run: there is no new input. |
| `SessionStart`, `TurnStart` | Run again. |
| `UnfinishedCalls` | `durable.hooks()` answers it, sending the calls back through `Actions`; the first answer that continues wins, so hooks after it aren't asked. |
| `ToolCall` | Runs again for every unfinished call, replayed or not. |
| `Authorize` | Only for a call that runs: one never started, one `on_resume` runs again, one an answer allows. Not for a replayed one. |
| `ToolResult` | Runs again for every unfinished call, on the replayed outcome too. |
| `Step`, `Request`, `Response`, `StepEnd`, `TurnEnd` | The turn goes on to its next model call. |

A hook that does something outside the session, such as posting a message, does it again on resume. Such a hook decides for itself whether it already did: from what the session or the call's result says, or from a record of its own.

## Each promise and its test

| Promise | Tests |
| --- | --- |
| A call never started is asked about and run | `a_new_process_resumes_from_each_point_a_crash_can_stop_at` (`crates/manifatura/tests/composition.rs`) |
| A finished call is replayed with its state writes and custom records, never run again | `a_turn_survives_a_restart_and_replays_what_finished` (`crates/manifatura-durable/tests/durable.rs`), `a_new_process_resumes_from_each_point_a_crash_can_stop_at`, `a_resumed_batch_replays_its_finished_calls` (`crates/manifatura-actions/tests/actions.rs`) |
| A call started without an outcome, or finished under other code, does what `on_resume` says | `after_a_crash_a_side_effect_waits_and_a_safe_call_runs_again`, `on_resume_can_refuse_a_call_that_started`, `a_new_process_resumes_from_each_point_a_crash_can_stop_at`, `a_call_finished_under_other_code_is_decided_by_on_resume` |
| Each start of a call is counted, across processes | `each_start_of_a_call_is_counted_across_processes` |
| `on_resume` can answer a call with what it found out, kept and replayed, with its custom records | `on_resume_can_answer_a_started_call_with_what_it_finds`, `an_answer_replaces_what_other_code_kept` |
| An abort while a call is looked up interrupts it | `an_abort_while_the_journal_looks_up_interrupts_the_call` (`crates/manifatura-actions/tests/actions.rs`) |
| A wait suspends again with the same token until answered, from any process | `a_turn_survives_a_restart_and_replays_what_finished`, `an_unanswered_wait_never_runs_the_call` |
| Every gate is asked: a denial wins, and each kind needs its own answer | `each_kind_of_wait_needs_its_own_answer`, `a_denial_wins_over_an_answer` |
| An answer holds for one start; allowing an interrupted call covers its gates | `an_answer_holds_for_one_start`, `allowing_an_interrupted_call_covers_its_gates` |
| An answer allows, refuses or gives the result | `a_turn_survives_a_restart_and_replays_what_finished`, `an_answer_can_refuse_a_call_or_give_its_result` |
| Another call under a recorded id is never replayed | `a_different_call_under_a_recorded_id_is_never_replayed` |
| A session keeps one batch, which survives a restart | `a_batch_is_kept_until_the_next_and_survives_a_restart_uncommitted` |
| A call isn't run unrecorded | `a_journal_error_suspends_rather_than_run_unrecorded`, `each_part_refuses_to_work_without_the_other`, `a_composition_missing_a_piece_refuses_to_run_calls` |
| What runs again on resume, as above | `which_hooks_run_again_on_resume` |
| `MemoryStorage` and `FileStorage` keep the `Storage` contract | `memory_and_file_storage_keep_the_storage_contract` (`StorageChecks`) |
