# Durable execution

`manifatura-durable` makes turns survive a crash and long waits, such as hours for a person's approval, and never runs a call twice unasked. It adds to the `Actions` runner of [`manifatura-actions`](actions.md), so core, the session's `Store` and the app's rules stay as they are.

Enable it with the `durable` feature on `manifatura`, or depend on `manifatura-durable` directly.

## Two places, two jobs

- **The session's `Store`** keeps the conversation, append-only. It has to outlive the process too, as `JsonlStore` does: resuming a session with no messages stops the turn (`no_history`), and the calls and answers stay in `Storage`.
- **`Storage`** keeps the calls of the batch in flight: started, completed (with the call's state writes and custom records), failed, or waiting for an answer (`PendingWait`).

Each call is kept under its session, the entry of the assistant message that made it, and its id, with the tool and input it was recorded for: a different call under the same id is never replayed. A session keeps one batch: a call of a new batch drops the session's previous one, whose results the session has recorded by then. `Storage::clear_session` drops a session's last batch when nothing will follow.

`MemoryStorage` keeps it in memory; `FileStorage` in one file per session, written to a temporary file, `fsync`ed and renamed into place, with a version that a later format won't read. Other backends (SQLite, Postgres, Redis) implement `Storage` and check it with `manifatura_durable::testing::StorageChecks` (the `testing` feature).

## Composing it

`.durable(…)` on `Actions` keeps each call in `Storage`, and each question its rules ask:

```rust
use manifatura::actions::Actions;
use manifatura::durable::{Durable, DurableActions, FileStorage, Recovery};
use manifatura::policy::{Effect, Policy};
use manifatura::store::JsonlStore;
use manifatura::{Agent, Runtime, SessionId, TurnOutcome};

let durable = Durable::from(FileStorage::open("./durable")?)
    // Safe to run again after a crash; anything else cut short waits for a person.
    .recovery(Recovery::new().retry(["read", "grep", "glob"]));
let approvals = durable.approvals();
let policy = Policy::new().allow(["read", "grep", "glob"]).default(Effect::Ask);

let rt = Runtime::builder()
    .provider(provider)
    .store(JsonlStore::new("./sessions")?)
    .runner(Actions::new().authorize(policy).durable(durable))
    .build();

let session = rt.session(&Agent::new("Be helpful."), SessionId::from("job-1"));
if let TurnOutcome::Suspended(s) = session.prompt("Clean up the build").await?.wait().await? {
    // Later, from any process:
    approvals.allow(s.data["token"].as_str().unwrap()).await?;
    session.resume().await?.wait().await?;
}
```

`DurableApprovals` lists what waits (`pending`) and answers it:

| Answer | Means |
| --- | --- |
| `allow` | This call. |
| `allow_always` | This call, and later ones in the same scope, for the rest of the session. |
| `allow_and_remember` | This call, and the grants the wait offers, from now on, kept in the first of its places. Where it offers none, as `allow_always`. |
| `allow_and_remember_in(place)` | The same, kept in the named one of its places. |
| `deny` | Refuse it; the reason goes back to the model. |
| `supply_result` | Answer the call without running it. |

A wait's `data` shows what each would cover: the `scope`, the `grants` and the `places`, beside the `tool`, `input`, `reason` and `agent`. They mean what they do for [`Approvals`](approvals.md#pending-requests).

For a person at a prompt, with calls that survive a crash, use `Durable` as the journal alone: `Actions::new().authorize(policy).approvals(&approvals).journal(durable)`. A session that waited with nobody there can go on at that prompt: what was answered while it waited isn't asked again.

What a tool asks while it runs (`actions::authorize`), such as `web_fetch` following a redirect to another host, goes through the same rules. A tool can't pause halfway for an answer that may come tomorrow, so what a rule asks about is refused; allow by rule the hosts it may follow.

## Answers

Every rule is heard about a call, before anything waits and again once a wait is allowed:

- **A denial wins,** whatever the other rules say and whatever was allowed: a rule that starts to deny while a call waits refuses it.
- **An answer covers the question it was given to:** the same [`kind`](actions.md#authorize), scope and reason. A rule that asks something else, one added while the call waited included, waits for an answer of its own, with a new token. The call runs once everything asked was allowed. Rules that ask for the same kind share one question.
- **It holds for one start.** A call that was allowed, started and crashed is asked about again if recovery runs it again.
- **Allowing a call recovery suspended** covers what it was approved for when it started, whoever answered then. Rules that ask the same again aren't put to anyone; one that asks something new is. A rule can still deny it. It grants nothing more, even as "always".
- **"Always" and grants cover what was shown.** They are given to the rule that asked when the call runs. If the rules changed while it waited, and the rule now offers other grants, the answer allows that call only.

## What happens on resume

| Kept for the call | What `Actions` does |
| --- | --- |
| nothing | Asks the `Authorize` hooks, then runs it. |
| `Completed`, `Failed` under the same code, or with no `code` given | Replays the outcome, its state writes and custom records; the tool doesn't run. |
| `Started`, no outcome | What [recovery](#recovery) says: `RunAgain` asks about it and runs it again; `Replay` answers `ToolFailure::Interrupted`; `Deny` refuses it; `Suspend` waits for a person, who allows it, refuses it, or gives its result; `Answer` gives the outcome the app found out, kept as the call's and replayed from then on. |
| `Completed`, `Failed` under other code | When `Durable` was given a `version` and the call was kept under another: what recovery says, as above, with `Replay` answering the kept outcome. |
| `Waiting` | Suspends the turn again, with the same token, whether a rule or recovery asked. |
| `Answered` | Allowed: asked about again, as [answers](#answers) says. Denied: fails `ToolFailure::Denied`. A result: answered with it, without running the tool. |
| another tool or input | Suspends the turn (`changed_call`). |

## Recovery

`Recovery` says what happens to a call that started and has no outcome:

```rust
let durable = Durable::from(storage)
    .version(env!("CARGO_PKG_VERSION"))
    .recovery(
        Recovery::new()
            .retry(["read", "grep"])   // safe to run again
            .max_starts(3)             // but not one that brings the process down each time
            .reconcile("open_pr", find_the_pr),
    );
```

Anything it doesn't name waits for a person (`interrupted`), as does everything without a `Recovery`.

A finished call is replayed, under whatever version it finished. When a new version may not accept what an old one gave, say `.on_version_change(VersionChange::Recover)`: a call that finished under another `version` is then decided as one cut short, reconciled or run again where `Recovery` names its tool, and otherwise waiting for a person (`changed_version`). Allowing it runs it again; `supply_result` answers it without.

For any other decision, `Durable::new(storage, code, on_resume)` takes a function instead. It gets a `Resuming`: the call and its `key` (session, batch and call id), whether its outcome is kept (`finished`), the `code` that recorded it, and `starts`, how many times it started across processes. With a `code`, such as the app's version, it is also asked about calls a deploy left finished under other code; with `None`, those are replayed.

### Finding out what a call did

A call that started and has no outcome may have taken effect: the process asked for a pull request and stopped before the answer. Running it again may open a second one; answering `Interrupted` leaves the model to guess. `reconcile` is async, so it can ask the system the call wrote to, and answer with what it finds:

```rust
let recovery = Recovery::new().reconcile("open_pr", move |r| {
    let forge = forge.clone();
    async move {
        match timeout(Duration::from_secs(10), forge.pr_marked(&r.key.to_string())).await {
            // It took effect: its result is the pull request.
            Ok(Ok(Some(pr))) => Resume::Answer(Recorded::new(Ok(ToolResult::ok(pr.url)))),
            // It didn't: opening it is safe.
            Ok(Ok(None)) => Resume::RunAgain,
            // No way to tell: a person decides.
            _ => Resume::suspend("unknown_outcome"),
        }
    }
});
```

- `Answer` is kept as the call's outcome under this code, with the state writes and custom records it carries, and replayed from then on; the tool doesn't run.
- The lookup and its clients are the app's, and so is how long it may take. An aborted turn stops it; the call stays started, and the next resume asks again.
- The tool makes the lookup exact by marking what it makes with [`CallKey::of(&cx)`](actions.md#a-key-for-each-call), such as a line in the pull request's body, which is the `key` the lookup gets.
- When the lookup has to run elsewhere or wait long, suspend instead: the app's own worker finds the wait with `pending_waits`, answers it with `WaitDecision::Result`, and resumes the session.

## What runs again on resume

Resuming runs the turn on from the session's history. The journal keeps what each call did, not what hooks did, so the hooks around an unfinished batch run again:

| Hook point | On resume |
| --- | --- |
| `Input` | Doesn't run: there is no new input. |
| `SessionStart`, `TurnStart` | Run again. |
| `UnfinishedCalls` | `Durable` answers it, sending the calls back through `Actions`; the first answer that continues wins, so hooks after it aren't asked. |
| `ToolCall` | Runs again for every unfinished call, replayed or not. |
| `Authorize` | Only for a call that runs: one never started, one recovery runs again, one an answer allows. Not for a replayed one. |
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
| Every rule is heard: a denial wins, and each kind needs its own answer | `each_kind_of_wait_needs_its_own_answer`, `a_denial_wins_over_an_answer` |
| An answer holds for one start; allowing an interrupted call covers its rules | `an_answer_holds_for_one_start`, `allowing_an_interrupted_call_covers_its_rules` |
| An answer covers only what was asked: a rule added while a call waits, or after a crash, is asked about | `a_rule_added_while_a_call_waits_is_asked_about`, `allowing_an_interrupted_call_covers_only_what_it_was_approved_for` (`crates/manifatura/tests/composed.rs`) |
| An answer given while a call waited holds whoever answers next | `an_answer_given_while_a_call_waited_holds_on_the_screen`, `a_rule_that_refuses_now_wins_over_a_kept_answer_on_the_screen` (`crates/manifatura/tests/composed.rs`) |
| A kept answer can hold for the session or grant a rule, and never more than was shown | `a_kept_answer_can_hold_for_the_session_or_grant_a_rule`, `a_kept_answer_never_grants_more_than_it_was_shown`, `an_interrupted_call_allowed_under_the_same_rules_is_not_asked_about_again` (`crates/manifatura/tests/composed.rs`) |
| The same rules ask a person now, or one who answers after a restart | `the_same_rules_ask_live_or_across_a_restart` (`crates/manifatura/tests/composed.rs`) |
| `Recovery` replays what finished, unless told otherwise after a version change, and repeats only what it names | `recovery_replays_what_finished_and_repeats_only_what_it_names`, `a_version_change_can_send_finished_calls_through_recovery` (`crates/manifatura/tests/composed.rs`) |
| Resuming without the session's history stops, and keeps the answer | `resuming_without_the_sessions_history_stops` |
| An answer allows, refuses or gives the result | `a_turn_survives_a_restart_and_replays_what_finished`, `an_answer_can_refuse_a_call_or_give_its_result` |
| Another call under a recorded id is never replayed | `a_different_call_under_a_recorded_id_is_never_replayed` |
| A session keeps one batch, which survives a restart | `a_batch_is_kept_until_the_next_and_survives_a_restart_uncommitted` |
| A call isn't run unrecorded | `a_journal_error_suspends_rather_than_run_unrecorded`, `each_part_refuses_to_work_without_the_other`, `a_composition_missing_a_piece_refuses_to_run_calls` |
| What runs again on resume, as above | `which_hooks_run_again_on_resume` |
| `MemoryStorage` and `FileStorage` keep the `Storage` contract | `memory_and_file_storage_keep_the_storage_contract` (`StorageChecks`) |
