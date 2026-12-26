# Actions

An agent's tool calls are actions. So is what a tool finds while it runs, such as a host to connect to. `manifatura-actions` (the `actions` feature, on by default) answers two questions about them: who may allow an action, and what a call did. Everything here is composed from pieces you can leave out. A runtime without `Actions` runs each call as the tool says.

## The whole composition

`Actions` is the runtime's runner, and is composed from three separate choices:

| Choice | Say it with | Left out |
| --- | --- | --- |
| What needs approval | `.authorize(rules)`: a `Policy`, `actions::ask(…)`, or your own [`Authorize`](#authorize) hooks | Every call is allowed. |
| Who answers | `.approvals(&approvals)`, `.on_approval(callback)`, or `.approver(yours)` | A call that needs approval is suspended (`no_approver`). |
| What is kept | `.journal(journal)` | Calls are kept in memory, for as long as the process runs. |

`.durable(durable)`, from [`manifatura-durable`](durable.md), makes the last two choices at once: it keeps each call and each question in `Storage`.

An app that follows rules and asks a person at a prompt:

```rust
use manifatura::actions::{Actions, Approvals};
use manifatura::policy::{Effect, Policy, Resources};
use manifatura::{Runtime, providers};

let approvals = Approvals::new();
let policy = Policy::new()
    .resources("web_fetch", Resources::host("url"))
    .allow(["read", "grep", "glob"])
    .default(Effect::Ask);

let rt = Runtime::builder()
    .provider(providers::from_env()?)
    .runner(Actions::new().authorize(policy).approvals(&approvals))
    .build();
```

The same rules, with answers that may come days later, from another process:

```rust
use manifatura::durable::{Durable, DurableActions, FileStorage, Recovery};
use manifatura::store::JsonlStore;

let durable = Durable::from(FileStorage::open(".myapp/durable")?)
    // Safe to run again after a crash; anything else cut short waits for a person.
    .recovery(Recovery::new().retry(["read", "grep", "glob"]));
let approvals = durable.approvals();

let rt = Runtime::builder()
    .provider(providers::from_env()?)
    .store(JsonlStore::new(".myapp/sessions")?)   // the conversation, which must outlive the process too
    .runner(Actions::new().authorize(policy).durable(durable))
    .build();
```

A person at a prompt, with calls that survive a crash, is `.approvals(&approvals).journal(durable)`.

Some of these add to what is there, and some replace it, so for the last kind the order matters:

| Call | What it does |
| --- | --- |
| `Actions::authorize`, `Runtime` and `Agent` `.hooks` | Adds rules. Every one is heard. |
| `Actions::approvals`, `on_approval`, `approver` | Replaces who answers. |
| `Actions::journal` | Replaces what is kept. |
| `Actions::durable` | Replaces both. |
| `RuntimeBuilder::runner` | Replaces the runner, with its rules. |
| `Agent::runner` | Replaces it for that agent and the sessions it starts. |

`.approvals(&approvals).durable(durable)` therefore waits in `Storage`, and `.durable(durable).approvals(&approvals)` asks at the prompt.

### Rules every agent follows

The runner brings the hooks it needs, so there is nothing else to register. It runs for every agent of the runtime, but an agent with a runner of its own uses that one, and the rules given to the runtime's `Actions` don't reach it. Rules that must hold whatever an agent brings go on the runtime, as hooks:

```rust
let rt = Runtime::builder()
    .provider(provider)
    .hooks(company_policy.hooks())                 // heard for every agent
    .runner(Actions::new().durable(durable))
    .build();
```

An agent's own runner still chooses who answers and what is kept. If it isn't an `Actions`, nothing would ask those rules, so the turn stops (`no_actions_runner`). Rules for one agent go on the agent (`Agent::hooks(policy.hooks())`), and are heard beside the others.

A runner of your own can wrap `Actions`, such as to trace calls: pass `run` and `hooks` on, and give it from `ToolRunner::inner` so it is still found.

[`examples/actions.rs`](../examples/actions.rs) runs the durable composition.

## What `Actions` does with a call

The `ToolCall` hooks run first and change the call as they like, such as repairing its input. `Actions` then sees the call as it will run:

1. **Replay.** If its journal has the call, a completed one gives back its outcome and its state writes and custom records, and doesn't run. One that started and has no outcome does what the journal says. A different call under the same id (another tool or other input) suspends the turn (`changed_call`). A turn aborted while the journal looks a call up, as a journal asking another system whether the call took effect may take a while, ends the call `ToolFailure::Interrupted`.
2. **Authorize.** It asks the `Authorize` hooks about the call, then puts what they ask to whoever answers. A refusal fails the call `ToolFailure::Denied`. An answer that comes later pauses the turn (`ToolFailure::Suspended`). With no hook, the call is allowed.
3. **Mark started** in the journal.
4. **Run** the tool.
5. **Record** its outcome in the journal, before any `ToolResult` hook words it.

When the journal fails, the call is suspended (`journal`) rather than run unrecorded.

## Authorize

`Authorize` is a hook event of `manifatura-actions`. It holds an `Action` (a name, an input, and the call's id when it is a tool call), and the tool when there is one. An `Authorization` answers it: `Allow`, `Deny(reason)`, `Ask(questions)`, or `Suspend { kind, data }`.

The rules are heard in the order registered, and nobody is asked until all of them were:

- **`Allow`** is no objection. It never answers for another rule that asks.
- **`Deny`** decides at once, whatever the others say, so nobody is asked about a call that is refused anyway.
- **`Ask`** wants a person's answer. The rules after it are still heard. Then `Actions` asks once for each `kind`, so two rules asking for an `approval` are one question, and one asking for another kind is a second.
- **`Suspend`** pauses the turn at once, for a hook that does its own waiting.

With no hook registered, nothing objects, so the action is allowed. What is checked is what the app registers: `Actions` without rules runs every call, as a runtime without it does, and nothing can tell an app that forgot its policy from one that means to run everything. The opposite mistake is caught: rules registered on an agent bring `required()`, which stops a turn whose runner would never ask them.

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

A rule of your own asks with a `Question`. `kind` names an approval of its own, and `remember` hears the answer, to keep what it grants:

```rust
use manifatura::actions::{Question, Request};

fn production_needs_an_operator() -> Hooks {
    Hooks::new().on(|e: Authorize, cx| async move {
        if e.action.input["target"] != "production" {
            return Authorization::Allow;
        }
        let request = Request::from_hook(&cx, e.action).reason("it changes production");
        Authorization::ask(Question::new(request).kind("operator"))
    })
}
```

Give a rule the same reason each time it asks the same thing. An answer kept [while the call waits](durable.md#answers) holds for the question that was shown, so a reason that changes, such as a count or a time, would be asked about again each time.

When several rules ask as one question, it shows the first one's scope with every reason, and offers no grant to remember: "always" is kept for the first rule only, since its scope is what was shown.

A tool asks about what it finds while it runs with `actions::authorize`:

```rust
let connect = Action::new("connect", json!({ "host": host })).summary(format!("connect to {host}"));
if let Authorization::Deny(why) = actions::authorize(&cx, connect).await {
    return Err(ToolError::msg(why));
}
```

A tool never asks about its own call: `Actions` did that before it ran. `web_fetch` asks this way before following a redirect to another host, as a `web_fetch` of where it goes.

What a running tool asks goes through the same rules, and to the same person when one is there. A tool can't pause for an answer that comes later, so with `.durable(…)`, or nobody to ask, what a rule asks about is refused.

When a paused turn resumes in the same process, it continues the batch: `Actions` replays the calls that finished and asks about the paused one again.

## Journals

`Journal` is what `Actions` consults: `lookup`, `start` and `record`, and two with defaults, for a journal that also keeps answers: `answer` gives the one it has to a question, so `Actions` asks only what has none, and `start_approved` says what a call was approved for as it starts. `MemoryJournal` keeps one batch per session in memory, which is enough to resume a paused batch in the same process. `manifatura-durable`'s `Durable` keeps calls in `Storage`, for a restart. Another journal checks itself against the contract with `manifatura_testing::JournalChecks` (the `actions` feature of `manifatura-testing`).

### A key for each call

`CallKey::of(&cx)`, in a tool, is the session, batch and id of the call it runs for. It is the same each time the call starts, in any process, so a service that takes an idempotency key can use it to do the work once:

```rust
let charge = Tool::new("charge", "Charge the customer.").run(|c: Charge, cx| async move {
    let key = CallKey::of(&cx).map(|k| k.to_string());   // None when detached
    billing::charge(c, key).await
});
```

## Asking a person

`actions::ask(names)`, `ask_when(check)` and `ask_by(check, scope)` are rules for an app without a policy: they ask about the calls they pick. `Approvals` keeps each question as a pending request any client can answer; `.on_approval` answers through a callback. See [approvals](approvals.md). An `Approver` of your own gets the action and the questions, one of each kind, and answers them (`Asked::Answered`) or suspends the call (`Asked::Suspend`).
