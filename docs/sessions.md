# Agents and sessions

## The pieces

| Type | What it is |
| --- | --- |
| `Agent` | Instructions, tools, hooks, and optionally a model, reasoning effort, output limit, step limit and env. A value: clone it, build it per request, keep a few. |
| `Runtime` | The provider, the store, the default model and env, and hooks for every session. Cheap to clone. |
| `Session` | One conversation, opened with `rt.session(&agent, id)`. Opening an id that is already open returns that session, with the agent it was opened with. |
| `Turn` | One prompt and everything it causes, until the model is done. |

```rust
let agent = Agent::new("You are a support agent for an online shop.")
    .name("support")              // recorded in the session's header
    .model("llamacpp/qwen3.5-9b")
    .reasoning(Effort::Low)
    .max_tokens(4_096)            // per reply
    .hooks(kit::max_steps(30))    // model calls since the last prompt; without it, no limit
    .estimator(kit::tokens::Chars) // counts what the provider hasn't reported yet
    .tools([&lookup, &refund]);
```

Context use (`context_tokens` in events, hooks and `SessionStatus`) is what the provider last reported. An agent's estimator adds the messages since, and the prompt before the first reply; without one, nothing is added. `kit::tokens::Chars` counts about 3.5 characters a token; an app can bring its own `Estimator`, such as the model's tokenizer.

## Turns and events

`Session::prompt` queues a turn and returns its handle. A turn's events arrive in order:

| Event | When |
| --- | --- |
| `InputQueued` | A prompt or steer is waiting, with its id: a prompt's turn id, or `Steered::input`. |
| `TurnStarted` | The turn began. |
| `InputPlaced`, `InputDropped` | A user message was recorded after its `Input` hooks, or a queued one won't be: a hook dropped it, or its turn ended first. |
| `StepStarted` | A model call is about to be made, with the context size. |
| `ReasoningDelta`, `TextDelta` | Reasoning and answer text as they stream. |
| `MessageAppended` | A reply (with its model call: model, usage, timing), a batch of tool results, or a note was recorded. |
| `MessageDropped` | A model call failed, and what it streamed won't be recorded; sent before any retry. |
| `ActionStarted`, `ActionLog`, `ActionResult` | A tool call started, logged a line, finished: what the tool did (`outcome`, its result or a `ToolFailure`), what the model got (`sent`), and how long it ran. |
| `Custom` | A hook or a tool recorded custom data; a tool's names its `call_id`, and comes before its result. |
| `Compacted` | A compaction was written. |
| `TurnCompleted` | The turn ended, with its `result`: `Ok(TurnStatus::Completed)`, `Ok(TurnStatus::Suspended { kind, data })`, or the same `Error` `turn.wait()` gives. |

Between turns, `StatusChanged` follows `set_model`, `set_reasoning` and `set_label`, `BranchChanged` follows `branch`, and `SessionClosed` says something panicked outside a turn, so the session takes no more work. Every event of something recorded names its `entry`. State writes send no event: read `state` when you show it.

`turn.next_event()` yields only that turn's events. `session.subscribe()` gives every event of the session, for a UI that outlives single turns. `turn.abort()` stops a turn at the next safe point: a streaming reply is cut off, running tools see their abort signal, and what finished is kept. The turn waits for running tools to return; with `Agent::abort_grace(wait)` set, a tool still running after `wait` is recorded as interrupted, and the turn ends without it.

### Watching a session

A client that shows a session needs it as it is now, then every change, with nothing missed and nothing repeated. `session.watch()` gives both at once: an `InFlight`, what the session has that its records don't show yet, and the events from that moment. No event falls between the two, and none is in both.

```rust
let (now, mut events) = session.watch();
let entries = session.path().await?;         // recorded, up to `now.leaf` at least
show(&entries);
if let Some(turn) = &now.turn {
    show_streaming(&turn.text, &turn.calls);  // the reply being written, the open tool batch
}
show_queue(&now.queued);                       // prompts and steers waiting
while let Ok(event) = events.recv().await {
    // `path` may have read past `now.leaf`: skip events for entries already shown.
    if event.entry().is_some_and(|e| shown(e)) { continue; }
    apply(event);
}
```

`InFlight` holds:

- `leaf`: the last entry whose event was sent before the watch. Everything up to it is in the store, and no later event names it.
- `status`, and `closed` when the session takes no more work.
- `turn`: the running turn's id and step, the text and reasoning streamed so far, and the calls of its open tool batch, each with its custom records and its result once it has one. These are recorded when the batch is.
- `queued`: the prompts and steers waiting, in order.

A client that falls behind the events (`RecvError::Lagged`) calls `watch` again and redraws. Opening a session is the same call, so there is one path, not two.

`turn.wait()` returns a `TurnOutcome` (`TurnOutcome::Replied(Reply)` or `TurnOutcome::Suspended(Suspended)`) or an `Error`. A suspended or interrupted session can continue without appending a new user message via `session.resume()`, and `session.inspect()` returns a read-only `SessionSnapshot` (`leaf`, `last_message_entry`, `last_role`, `unanswered_calls`, `last_branch`, `entry_count`):

| Error | Meaning |
| --- | --- |
| `Error::Model(e)` | The model call failed and no hook retried it; `e.kind` says why (`ContextOverflow`, `Auth`, `RateLimited`, …). |
| `Error::Stopped(s)` | A hook ended the turn (`HookCx::stop`); `s.kind` and `s.data` are the hook's own, such as `"max_steps"` and `{"limit": 30}`. |
| `Error::Panicked(p)` | Something the turn ran panicked; `p.hook` names the hook when it was one. |
| `Error::Compaction(e)` | A compaction failed: the compactor's own error, or a plan that names a message the context lacks. |
| `Error::NoModel` | Neither the agent nor the runtime names a model. |
| `Error::NoEntry(id)` | `branch` named an entry the session doesn't have. |
| `Error::Aborted` | The turn was aborted. |
| `Error::Store(e)` | The store failed. |
| `Error::Closed(why)` | The session takes no more work: its worker is gone, or something panicked outside a turn (`why`). |

Each variant carries its facts; `Display` gives a line for logs. An app words an error for its users itself.

## Steering

While a turn runs, `session.steer(text)` adds a user message at the turn's next safe point: after the tool calls running now, before the next model call. A steer that arrives while the model writes what would be its last reply keeps the turn going. A message for after the current work is a `prompt`, which queues the next turn.

```rust
match session.steer("use the staging database") {
    Some(steered) => println!("taken by turn {}", steered.turn),
    None => { session.prompt("use the staging database").await?; } // no turn running
}
```

`steer` returns `None`, and drops the text, when no turn is running. `steer_turn(turn, text)` steers only the turn it names, and returns `None` when another turn runs: a client that steers what it saw running can't reach a later turn by mistake.

Every steer passes through the session's `Input` hooks, as a prompt does, and `hook::Input::kind` says where it came from: `Prompt`, `Steer`, `HookSteer` (`HookCx::steer`) or `Continuation` (`Next::Continue`). `kit::max_steps` starts its count again at a prompt or a person's steer, so a turn someone keeps steering doesn't run out of steps, and leaves it at a hook's, so a hook can't keep a turn going past the limit.

## State

Sessions carry a small key–value state, recorded like everything else and restored on resume. Tools and hooks read and write it; so can the app:

```rust
session.set_state("tier", "gold").await?;
let tier: Option<String> = session.state("tier").await?;
session.set_state("tier", serde_json::Value::Null).await?; // removes it
```

Writes from tools and hooks are applied at the loop's next safe point, never between a tool call and its result.

## The session tree

A session is an append-only list of entries, each with an id and a parent. The conversation is the path from the newest entry back to the first. That makes branching cheap:

```rust
let entries = session.entries().await?;
let earlier = entries[4].id.clone();
session.branch(Some(earlier)).await?; // the next prompt continues from there
```

The other branch stays in the store, and the choice is recorded too: a session reopens on the branch it was left on, at its last entry, even when nothing was sent after the switch. Model changes (`set_model`, `set_reasoning`) and labels (`set_label`) are recorded too; `set_reasoning(EffortChoice::Default)` goes back to the model's default effort, sending none. `append_custom(kind, data)` records anything of the app's own, which never reaches the model.

Each model call is recorded beside its reply (`Record::ModelCall`): the model, its `Usage`, its `Timing` and its `StopReason`, which `Event::MessageAppended` carries too. The stop reason tells a reply the model finished (`Stop`) from one cut off at the output limit (`Length`), aborted or failed; a hook that acts on it reads it in `hook::Response`. `Usage` has what the provider reports: tokens, and when it says so the cost (in picodollars) and the service tier. manifatura prices nothing; an app that shows spend prices the calls itself, one by one. `session.status()` gives the context's size as the next request would send it: `context_tokens`, measured by the provider up to the last reply, and the model's `context_window`.

When a session is opened, its history is read from the store as it is. Tool calls a process that died left without results stay so until the next turn, which first gives each one `ToolFailure::Interrupted` through the `ToolResult` hooks and records the results ([When a call fails](hooks.md#when-a-call-fails)).

Stores implement `Store`: `JsonlStore` writes one file per session, `MemoryStore` keeps them in memory. `rt.store().list()` lists sessions, with the agent named in each and when it last changed.

A store may refuse an id that isn't safe as a file name (`SessionId::is_path_safe`: ASCII letters, digits, `.`, `_` and `-`, not starting with `.`), as `JsonlStore` does. The ids manifatura makes, `SessionId::new()` and a child's, always are.

To check a store of your own, `manifatura::testing::StoreChecks` (the `testing` feature) runs everything the `Store` docs promise against it: order, every record coming back unchanged, listing, reopening, ids, claims, concurrent appends and delete. It opens new storage for each check, as often as the check asks, so two handles stand for two processes and opening again after a drop stands for a restart:

```rust
StoreChecks::new(|| {
    let dir = Arc::new(tempdir());
    move || Arc::new(JsonlStore::new(dir.path()).unwrap()) as Arc<dyn Store>
})
.deletes() // delete is expected to work; without this, to refuse
.shared()  // another handle's claim on a held session is a conflict
.run()
.await
.assert_passed();
```

A new session is stored with its first record, such as its first message, a label or a model change; opening one and reading it leaves nothing in the store.

One process writes a session at a time. A session claims it in the store (`Store::claim`): one the store has when it is first read, a new one when it is first written. It releases the claim when its last handle is dropped: a turn running then, or queued, finishes first, as dropping a `Turn` doesn't abort it. `JsonlStore` holds a lock on `<id>.lock` meanwhile and removes the file as it lets go, so a second process that opens the session gets a `StoreError` whose `is_conflict()` is true, naming the process that holds it; reading the session with `store.load` needs no claim. The lock is the operating system's, so a process that dies lets go of it: the file it leaves behind blocks no one.

The claim is per store, not per runtime. Runtimes that share one store (the same `Arc<JsonlStore>`, say) count their claims together, so two of them can open the same session and both write to it, which interleaves its records. Keeping to one writer per session is then the app's job. Two `JsonlStore`s on the same directory conflict as two processes do, even within one process.

### Sessions started by other sessions

A session can start another agent in a session of its own, a child: the app with `Session::child(&agent)`, a tool with `ToolCx::child(&agent)`, a hook with `HookCx::child(&agent)`. A child is an ordinary session whose header records where it comes from (its `Lineage`). [Agents that start agents](child-agents.md) covers them, and what to know before starting them from tools and hooks.

### Going back

`Session::path` is the current branch, from the first entry to the one the next message follows. To go back to before a message, branch to that message's parent: `session.branch(entry.parent_id.clone())`.

To try a different prompt without moving the original session, fork at a user message. Pass the message's entry id (not its parent's) and an unused session id of your choice:

```rust
let fork = session.fork(message_id, new_session_id).await?;
fork.prompt("Try a different approach.").await?.wait().await?;
```

The fork copies the history **before** that message, even if the message is on another branch. Forking at the first user message gives you an empty conversation. The fork uses the same agent and current model and reasoning settings but has its own history, no label and no parent session. It does not send the selected message or change files.

The fork copies state and custom records from the selected message's ancestors, not from sibling branches. Copying a snapshot reference does not restore files or give the fork a separate working directory.

With the `snapshots` feature (the `manifatura-snapshots` crate), a hook snapshots the working directory as each turn starts, as a git tree in a repository of its own (never the project's `.git`; what `.gitignore` leaves out is left out), and records it in the session:

```rust
use manifatura::snapshots::{Snapshots, before};

let snapshots = Snapshots::new(data_dir.join("snapshots.git"));
let agent = Agent::new("…").hooks(snapshots.hooks());

// Later: the files as they were before message `id`, and the conversation too.
let path = session.path().await?;
if let Some(tree) = before(&path, &id) {
    let restored = snapshots.restore(env, &tree).await?; // files changed since written back, new ones removed
}
let parent = path.iter().find(|e| e.id == id).and_then(|e| e.parent_id.clone());
session.branch(parent).await?;
```

`Snapshots::changes` lists what differs from a snapshot, for a preview. To be able to undo a restore, take a snapshot first: it is the recovery point, `Snapshots::diff(env, &now, &tree)` previews the restore from it without taking another, and restoring it puts the files back.

```rust
let now = snapshots.take(env).await?;                  // the recovery point
let preview = snapshots.diff(env, &now, &tree).await?; // what the restore will change
snapshots.restore(env, &tree).await?;
// Later, to undo it:
snapshots.restore(env, &now).await?;
```

`Snapshots::read(env, &tree, path)` gives a file as a snapshot has it, to show what changed inside it.

Two apps with sessions in one checkout can share a snapshot repository. A snapshot that finds the other's git using the repository's index waits for it, for up to a few seconds, then fails saying so; a restore uses an index of its own. Neither keeps another app from writing the files while a restore puts them back.

 Snapshots run `git` through the env; for a repository in a directory a sandbox keeps commands from writing to, use `Snapshots::unsandboxed(true)` on an env that allows it.

## Compaction

Nothing compacts by itself. When the context grows too long, a compaction summarises older messages and keeps recent ones:

```rust
use manifatura::kit::Summarizer;

let summarizer = Arc::new(Summarizer::default()); // keeps the last 20k tokens, at most a quarter
let report = session.compact(summarizer, Some("the refund decision".into())).await?;
println!("{} → {} tokens", report.tokens_before, report.tokens_after);
```

The summary goes in front of the model as the compactor wrote it; `kit::Summarizer` starts its summaries with a line that says what they are (`kit::compaction::SUMMARY_PREFIX`). The cut never separates a tool result from its call, and the previous summary is handed to the next one. Where it falls, and the report's token counts, follow the agent's estimator; without one, everything but the last message is summarised. The session keeps every message; the summary only changes what the model sees.

A compactor can use `CompactCx::custom` to record diagnostics outside the conversation. The session saves these records and emits `Custom` events even when the compactor returns an error.

Hooks in `kit::compaction` decide when, if you would rather not, or keep the requests small without summarising:

| Hook | What it does |
| --- | --- |
| `on_overflow(compactor)` | When the provider reports a context overflow, compacts once and retries the call. |
| `auto(threshold, compactor)` | Compacts before the next call when the context passes `threshold` of the window (e.g. `0.8`). A finished answer waits until another request, even across a resume. |
| `drop_old_results()` | Leaves the results of turns before the previous one out of what is sent, as a one-line stub, without touching the session. Short results, errors and tools that keep their results go whole. A turn past 70% of the window drops its own oldest results down to 50%, in one batch, so the start of each request stays the same and the prompt cache keeps working. `DropResults` sets the turns kept, the size kept and the shares. |
| `trim_results(keep_recent, max_chars)` | Shortens old, long tool results in what is sent, without touching the session. |

Keep the ceiling of `drop_old_results` below the threshold of `auto` so ordinary requests can shed old results first. The `Step` hook checks the last reported usage plus new messages before `Context` trims the next request. A large new message can therefore cross both thresholds at once. Before compaction, `drop_old_results` also replaces large successful outputs in the prefix being summarised with a short marker. Calls, short results, errors and results of tools marked `keep_results` or absent from the agent’s tool list remain available to the summariser. The recent suffix stays intact.

`Summarizer::small()` keeps 6k recent tokens, for small context windows. A summary may run to `max_tokens` (4,096 by default), and a reasoning model's reasoning counts against it: one that reaches the limit fails the compaction, with the reason, rather than standing in cut off. Set `retry_max_tokens` to allow one retry after a cutoff if the model permits a larger budget. Use `record_attempts(kind)` to save size, timing, usage and stop reason for each attempt without the transcript or reply. A `BeforeCompact` hook can change the plan, supply its own summary or cancel.
