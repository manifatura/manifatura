# Actions

An agent's tool calls are actions. So is what a tool finds while it runs, such as a host to connect to. `manifatura-actions` (the `actions` feature, on by default) answers two questions about them: who may allow an action, and what a call did. Everything here is composed from pieces you can leave out. A runtime without `Actions` runs each call as the tool says.

## The whole composition

An app that asks a person, follows rules, and survives a restart composes it like this:

```rust
use std::sync::Arc;
use manifatura::actions::{Actions, Approvals};
use manifatura::durable::{Resume, Durable, DurableApprovals, FileStorage, Storage};
use serde_json::json;
use manifatura::policy::{Effect, Policy, Resources};
use manifatura::{Runtime, providers};

let storage: Arc<dyn Storage> = Arc::new(FileStorage::open(".durable")?);
let durable = Durable::new(storage.clone(), None, |r| async move {
    match r.call.name.as_str() {
        // Safe to run again after a crash; anything else waits for a person.
        "read" | "grep" | "glob" => Resume::RunAgain,
        _ => Resume::Suspend {
            kind: "interrupted".into(),
            data: json!({ "tool": r.call.name, "input": r.call.input }),
        },
    }
});
let waits = DurableApprovals::new(storage);   // answered from any process
let approvals = Approvals::new();             // answered while the turn waits
let policy = Policy::new()
    .resources("web_fetch", Resources::host("url"))
    .default_for("read", Effect::Allow)
    .default(Effect::Ask);

let rt = Runtime::builder()
    .provider(providers::from_env()?)
    .runner(Actions::new().journal(durable.clone()))
    .hooks(durable.hooks())
    .hooks(durable.gates([waits.gate_by(|a| a.name == "deploy", "approval")]))
    .hooks(policy.hooks(&approvals))
    .build();
```

Each line adds one thing, and any of the hooks can go:

| Line | What it adds |
| --- | --- |
| `.runner(Actions::new().journal(durable.clone()))` | Runs each call in a fixed order: replay, authorize, mark started, run, record, keeping each call in `durable`'s `Storage`, so a restart replays what finished. `Actions::new().journal(MemoryJournal::new())` keeps them only while the process runs. |
| `Durable::new(storage, code, on_resume)` | `on_resume` decides each call a resuming batch finds started without an outcome, as after a crash, and, when `code` names the code running now, each call that finished under other code: replay it, run it again, refuse it, wait for a person, or answer it with what the app found out. It is async, so it can ask the system the call wrote to. |
| `.hooks(durable.hooks())` | After a restart, the session's unanswered calls go back through `Actions` instead of being interrupted. |
| `.hooks(durable.gates(…))` | Waits answered from any process, hours later if need be. |
| `.hooks(policy.hooks(&approvals))` | Rules that allow, ask about or deny each action, asking through `approvals`. |

The hook bundles can be registered in any order: each answers `Authorize`, and every one must allow. [`examples/actions.rs`](../examples/actions.rs) runs this composition.

## What `Actions` does with a call

The `ToolCall` hooks run first and change the call as they like, such as repairing its input. `Actions` then sees the call as it will run:

1. **Replay.** If its journal has the call, a completed one gives back its outcome and its state writes and custom records, and doesn't run. One that started and has no outcome does what the journal says. A different call under the same id (another tool or other input) suspends the turn (`changed_call`). A turn aborted while the journal looks a call up, as a journal asking another system whether the call took effect may take a while, ends the call `ToolFailure::Interrupted`.
2. **Authorize.** It asks the `Authorize` hooks about the call. The first that denies decides, and the call fails `ToolFailure::Denied`. The first that suspends pauses the turn (`ToolFailure::Suspended`). With no hook, the call is allowed.
3. **Mark started** in the journal.
4. **Run** the tool.
5. **Record** its outcome in the journal, before any `ToolResult` hook words it.

When the journal fails, the call is suspended (`journal`) rather than run unrecorded.

## Authorize

`Authorize` is a hook event of `manifatura-actions`. It holds an `Action` (a name, an input, and the call's id when it is a tool call), and the tool when there is one. An `Authorization` answers it: `Allow`, `Deny(reason)`, or `Suspend { kind, data }`.

The rule of the event: every hook registered must allow. The first that denies or suspends answers, and the rest aren't asked. With no hook registered, nothing objects, so the action is allowed. What is checked is what the app registers: `Actions` with only a journal runs every call, as a runtime without it does. An app that leaves out its policy or approval hooks runs every call too, and nothing can tell it apart from one that means to, so register them where the runtime is built. The opposite mistake is caught: those bundles bring `required()`, which stops a turn whose runner would never ask them.

```rust
use manifatura::actions::{Authorization, Authorize};
use manifatura::Hooks;

fn no_internal_hosts() -> Hooks {
    Hooks::new().on(|e: Authorize, _cx| async move {
        match e.action.input["host"].as_str() {
            Some(host) if host.ends_with(".internal") => {
                Authorization::Deny(format!("{host} is internal"))
            }
            _ => Authorization::Allow,
        }
    })
}
```

A tool asks about what it finds while it runs with `actions::authorize`:

```rust
let connect = Action::new("connect", json!({ "host": host })).summary(format!("connect to {host}"));
if let Authorization::Deny(why) = actions::authorize(&cx, connect).await {
    return Err(ToolError::msg(why));
}
```

A tool never asks about its own call: `Actions` did that before it ran. `web_fetch` asks this way before following a redirect to another host, as a `web_fetch` of where it goes.

The bundles that answer `Authorize` (`ask`, `Approvals::ask_by`, `Policy::hooks`, `Durable::gates`) bring `actions::required()`. It stops a turn whose runner isn't `Actions` (`no_actions_runner`), since its hooks would never be asked. When a turn paused by one of them resumes in the same process, it continues the batch: `Actions` replays the calls that finished and asks about the paused one again.

## Journals

`Journal` is what `Actions` consults: `lookup`, `start` and `record`. `MemoryJournal` keeps one batch per session in memory, which is enough to resume a paused batch in the same process. `manifatura-durable`'s `Durable` keeps calls in `Storage`, for a restart. Another journal checks itself against the contract with `manifatura_testing::JournalChecks` (the `actions` feature of `manifatura-testing`).

## Asking a person

`actions::ask(names, asker)`, `ask_when(check, asker)` and `ask_by(check, scope, asker)` ask through a callback; `Approvals` keeps each question as a pending request any client can answer. See [approvals](approvals.md).
