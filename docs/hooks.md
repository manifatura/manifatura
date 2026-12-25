# Hooks

The loop runs the model and the tools and records what happens; everything else is a hook. A hook is an async closure whose argument's type picks the point in the loop it runs at:

```rust
use manifatura::{Agent, hook};

// Small models send `"30"` for a number: fix it before the call runs.
let agent = Agent::new("You are a coding agent.").on(|mut e: hook::ToolCall, _cx| async move {
    if let Some(n) = e.call.input["timeout"].as_str().and_then(|n| n.parse::<u64>().ok()) {
        e.call.input["timeout"] = n.into();
    }
    e
});
```

The event comes by value and the hook returns what the loop uses next, so a hook can hold the event across any `await`: a prompt on a terminal, a request to a policy service.

## Points in the loop

A turn runs these points in this order:

```text
  prompt(text)
    UnfinishedCalls → Interrupt | Continue(tools), when unanswered calls exist
    Input            → the text, changed, or dropped
    TurnStart
    loop:
      Step           → instructions and tools for this model call
      Context        → the messages sent (not persisted)
      Request        → the final request
      the model streams its reply
      ModelError     → Retry | Fail
      Response       → the reply, then recorded
      StepEnd        (usage, context size)
      no tool calls  → leave the loop
      ToolCall       → the call as it will run, for each call
      the runner runs each call, in parallel unless a tool is sequential
      ToolResult     → each result, then recorded
    TurnEnd          → Done | Continue
```

| Event | Gets | Returns | With several hooks |
| --- | --- | --- | --- |
| `SessionStart` | whether the session existed | `()` | all run |
| `Input` | a user message's text and `kind` (`Prompt`, `Steer`, `HookSteer`, `Continuation`) | `Option<Input>`: `None` drops it; a dropped prompt ends the turn without a model call | chained; `None` stops |
| `TurnStart` | | `()` | all run |
| `UnfinishedCalls` | unanswered tool calls and available tools | `UnfinishedDecision`: `Interrupt` or `Continue(tools)` | the first `Continue` wins; default `Interrupt` |
| `Step` | the instructions and tools for the next model call | `Step` | chained |
| `Context` | the messages for this call | `Context`: changes apply to this call only | chained |
| `Request` | the request as it will be sent | `Request` | chained |
| `ModelError` | the provider's error and the attempt | `Recover::Retry` or `Recover::Fail` | the first `Retry` wins |
| `Response` | the reply, its usage and stop reason | `Response`, then recorded | chained |
| `StepEnd` | usage, context tokens, the window | `()` | all run |
| `ToolCall` | the call | `ToolCall`: the call as it will run, another tool or other input; the call id is kept | chained |
| `ToolResult` | the call, its outcome, and any `state_writes`/`custom` records the tool wrote | `ToolResult`, then recorded | chained |
| `TurnEnd` | the final reply and the turn's usage | `Next::Done` or `Next::Continue(text)` | the first `Continue` wins |
| `BeforeCompact` | the compaction plan | `Proceed(plan)`, `Summary(text)` or `Cancel` | chained; `Summary` and `Cancel` stop |
| `Compacted` | the summary and the token counts | `()` | all run |
| `Event` | each live event, except `action.log` | `()` | all run, inline |

Hooks on the runtime (`RuntimeBuilder::on`) run before the agent's (`Agent::on`), each in the order added. `Event` hooks run inside the loop: keep them quick, and use `Session::subscribe` for slow consumers.

## Hook events of your own

The loop runs hooks at its own moments (the table above). An app can define hook events of its own by implementing `HookEvent` on a type. The trait says how the answers of several hooks combine:

- whether each hook passes the event on, changed or not;
- whether every hook sees the same event;
- whether one hook's answer stops the rest.

`cx.run(event)` runs that type's hooks, from a tool (`ToolCx`) or a hook (`HookCx`). They're registered with `.on(...)` like any other, and subagents inherit them. Time a tool spends waiting on them, such as a person deciding, doesn't count toward its `duration_ms`.

`actions::Authorize` is such an event, from `manifatura-actions`: whether an action may happen. The `Actions` runner asks it about each tool call, and a tool asks it about what it finds while it runs, such as a host to connect to, with `actions::authorize(&cx, action)` ([actions](actions.md)).

## What a hook can do

The second argument, `HookCx`, reads the session and asks the loop for changes:

| Method | What it does |
| --- | --- |
| `session_id()`, `turn_id()`, `step()` | Where the hook runs. |
| `tools()`, `tool(name)` | The tools of the current step. |
| `state(key)`, `set_state(key, value)`, `clear_state(key)` | The session's state. |
| `note(text)` | A note the model sees with its next call. |
| `steer(text)` | A user message at the turn's next safe point. To keep a turn going from `TurnEnd`, return `Next::Continue`. |
| `compact(compactor, focus)` | Compacts before the next model call. |
| `custom(kind, data)` | Records data of the app's own, never sent to the model. |
| `stop(kind, data)` | Ends the turn at the next safe point, as `Error::Stopped` with the hook's own `kind` and `data`. With `abort()` too, it stops what is running now, and the turn still ends as stopped. The first stop of a turn wins. |
| `suspend(kind, data)` | Pauses the turn cleanly at the next safe point as `TurnOutcome::Suspended` with `kind` and `data`. Continue later with `Session::resume()`. |
| `leaf()`, `last_message_entry()`, `last_branch()`, `entry_count()` | Zero-I/O boundary facts on the current branch without reloading the store. |
| `child(agent, id)` | Opens (or reopens, when `id` exists) another agent in a child session ([Agents that start agents](child-agents.md)). |
| `agent()`, `lineage()`, `root()` | The session's agent, and where the session comes from when another one started it. |
| `env()`, `abort()`, `status()`, `entries()` | The env, the abort signal, the model and context use, the session's entries. |
| `run(event)` | Runs the hooks for a hook event of your own ([Hook events of your own](#hook-events-of-your-own)). |
| `runner::<R>()` | The session's tool runner, when it is an `R`. |

Changes are applied at the loop's next safe point: before a model call or at the end of the turn, never between a tool call and its result.

### When a call fails

The loop writes nothing for the model. A call that ends without its tool's own result reaches the `ToolResult` hooks as `Err(ToolFailure)`, and the agent's hook says what the model reads:

| `ToolFailure` | When |
| --- | --- |
| `Unknown { known }` | No tool by that name; `known` lists the ones there are. |
| `InvalidInput { error }` | Not a JSON object, not text for a text tool, or not the tool's input type; `error` is the parser's message. |
| `Denied { reason }` | The runner refused it, such as an `Authorize` hook of `manifatura-actions` denying it; the reason is the hook's own. |
| `Panicked { message }` | The tool panicked. |
| `Output { error }` | The tool's output couldn't be serialised. |
| `Interrupted` | The call never finished: it outlived `Agent::abort_grace`, or the process stopped before its result was recorded. The next turn records the result before its prompt. |
| `Suspended { kind, data }` | Never reaches these hooks: the turn pauses instead ([tools](tools.md#a-call-that-cant-settle-yet)). |

```rust
let agent = Agent::new("…").on(|mut e: hook::ToolResult, _cx| async move {
    if let Err(failure) = &e.result {
        let text = match failure {
            ToolFailure::Denied { reason } => format!("The user said no: {reason}"),
            ToolFailure::Interrupted => "Interrupted; check what it did before retrying.".into(),
            other => other.to_string(),
        };
        e.result = Ok(ToolResult::error(text));
    }
    e
});
```

`kit::tool_failures()` is such a hook, ready-made: it words each failure, and a hook added before it can word some its own way. A failure that no hook answers reaches the model as an error result with no text. A tool's own error (`Err` from its closure) is its words, and arrives as `Ok` with `is_error` set. `ToolFailure`'s `Display` is for logs; the model reads it only if the hook passes it on.

Anthropic's API marks an error result as one. Chat Completions and the Responses API have no such mark, so there the model reads only the text: an app on those that wants a failure read as one says so in the words, such as `Error: …`.

A hook that panics in a turn fails it with `Error::Panicked`, whose `hook` names it (`Some("Step")`), and the session goes on. One that panics outside a turn (`SessionStart`, or while compacting) closes the session: every call after fails with `Error::Closed(Some(p))`, the same panic.

## Bundles

A bundle of behaviour is a function returning `Hooks`, added with `.hooks(…)` on an agent or a runtime:

```rust
use manifatura::{Hooks, hook};

/// Logs every tool call and its result.
fn audit() -> Hooks {
    Hooks::new()
        .on(|e: hook::ToolCall, cx| async move {
            println!("[{}] {} {}", cx.session_id(), e.call.name, e.call.input);
            e
        })
        .on(|e: hook::ToolResult, _cx| async move {
            match &e.result {
                Ok(result) => println!("  → {} bytes{}", result.output.len(), if result.is_error { ", failed" } else { "" }),
                Err(failure) => println!("  → failed: {failure}"),
            }
            e
        })
}
```

`kit` is a set of such bundles:

| Bundle | What it does |
| --- | --- |
| `kit::catalog()` | Deferred tools behind `find_tools` and `run_tool`, with `kit::CatalogProvider` (see [tools](tools.md)). |
| `kit::repair()` | Fixes inputs small models get wrong: `"30"` for a number, objects sent as JSON strings, a bare value for a one-field tool. |
| `kit::retry()`, `kit::Retry` | Retries model calls that failed on a rate limit, the provider's side or the network, with backoff (see [models](models.md)). |
| `kit::max_steps(n)`, `kit::MaxSteps` | Ends a turn that makes more than `n` model calls since the last prompt or steer, as `Error::Stopped` with kind `"max_steps"`. Core has no limit of its own. |
| `kit::compaction::on_overflow(c)`, `auto(t, c)`, `drop_old_results()`, `trim_results(n, chars)` | Compaction on overflow, past a threshold, older turns' tool results left out, and shorter old tool results (see [sessions](sessions.md)). |
| `kit::system_delta()` | Keeps the first system prompt and sends later changes as notes (see [system prompts](system-prompts.md)). |

Order matters where bundles change the same thing: add `system_delta` last.

Asking someone before a call lives in `manifatura-actions` (the `actions` feature), with `actions::Actions`, the tool runner that hears its `Authorize` hooks about each call as it will run and asks whoever answers. These are rules to give it (`Actions::authorize`) or an agent:

| Bundle | What it does |
| --- | --- |
| `actions::ask(names)` | Asks before calls of the named tools. "Always" allows the tool for the session. |
| `actions::ask_when(check)` | Asks before calls `check` picks out, such as dangerous commands. "Always" allows only the same call again. |
| `actions::ask_by(check, scope)` | The same, with "always" covering whatever `scope` says: a tool, a command, a server. |

Each brings `actions::required()`, which stops a turn whose runner isn't `Actions`, and continues a batch `Actions` suspended in this process when the session resumes.

## Programs as hooks

A hook a user writes without building the app is a program: it runs on an event, gets the event as JSON on its standard input, and answers with JSON on its standard output. `kit::command` turns such programs into the hooks above, in the contract of the Agent Plugins specification's portable hooks (§7.3), which Codex and Copilot also read:

| Event | The hook it becomes | What the program can do |
| --- | --- | --- |
| `SessionStart` | `SessionStart` | add context |
| `UserPromptSubmit` | `Input`, for prompts and steers | refuse the prompt (`deny`), add context |
| `PreToolUse` | `actions::Authorize`, for tool calls | refuse the call (`deny`), add context; `allow` only means no objection |
| `PostToolUse` | `ToolResult` | add context |
| `Stop` | `TurnEnd` | keep the turn going (`continue`, with `reason` as the next message) |

```rust
use std::time::Duration;
use manifatura::kit::command::{CommandHook, CommandHooks, HookEnv, HookPoint, Limits, OnFailure};

let check = CommandHook::new(
    HookPoint::PreToolUse,
    ["/usr/local/bin/check-push"],
    Limits::new(Duration::from_secs(10), 64 * 1024),
    OnFailure::Block,
)
.matching(|a| a.name == "exec_command");
let hooks = CommandHooks::new([check], HookEnv::Session, |a| {
    (a.name == "exec_command").then(|| "shell".to_string())
})?;
let agent = Agent::new("You help.").hooks(hooks.hooks());
```

- **What counts as an answer.** Exit 0 and nothing printed is no opinion; exit 0 and a JSON object (`decision`, `reason`, `additional_context`) is an answer. Anything else is a failure, never a decision: another exit code, running past the timeout, printing past the output limit, output that isn't a JSON object, a decision the event doesn't take. `OnFailure::Ignore` treats a failure as no opinion; `OnFailure::Block` refuses the prompt or the call, and only applies where there is one to refuse.
- **Every limit is the app's.** `Limits` (timeout, output bytes) and `OnFailure` are required: manifatura has no default for either. Nothing bounds how often a `Stop` program keeps a turn going; `kit::max_steps` does. `continuation_active` tells it the turn is already going on from a `continue`.
- **Where they run.** Each program starts through an env (`Env::spawn`): the session's (`HookEnv::Session`), with its sandbox, or one the app gives (`HookEnv::Given`), such as a sandbox set up for hooks alone.
- **Several on one event** run at once, and what they say doesn't depend on the order they finish in: any `deny` refuses, contexts are added in the order the hooks were given, `continue` reasons are joined. Context reaches the model as a note.
- **When `SessionStart` runs.** Once per new session, a fork included: not on a resume, and not in a session another one started, such as a subagent's. What it adds is kept in the session's state and added again after each compaction, without running the program.
- **What it can't do.** A program can't change a tool's input or result; a closure can.
- **Trust is the app's.** `CommandHook::digest` hashes a hook's definition and the files its argv names, for an app keeping which hooks a person trusts. Each run is kept as a custom record (`command_hook`): its event, argv, what it said or why it failed, how long it took.

## Recipes

### Ask before a tool runs

`on_approval` is your UI. An aborted turn stops the wait, and the call, which never ran, is `ToolFailure::Interrupted`.

```rust
use manifatura::actions::{Actions, Answer, ask};

let agent = Agent::new("…").tools(tools::file_tools());
let rt = Runtime::builder()
    .provider(provider)
    .runner(Actions::new().authorize(ask(["apply_patch"])).on_approval(|r| async move {
        match my_ui::confirm(&r.action.name, &r.action.input).await {
            my_ui::Choice::Yes => Answer::Allow,
            my_ui::Choice::Always => Answer::AllowAlways,
            my_ui::Choice::No(reason) => Answer::Deny(reason),
        }
    }))
    .build();
```

For questions answered somewhere other than where the agent runs (a web page, another person, a client that reconnects), use `actions::Approvals`, and for rules about which tools and commands may run, `manifatura-policy`: see [approvals](approvals.md).

### A tool that appears when it is needed

A `Step` hook runs before every model call, so the tools can follow the session's state:

```rust
let agent = Agent::new("You handle support. Refunds need an escalated case.")
    .tool(&escalate) // sets the "escalated" state
    .on(move |step: hook::Step, cx| {
        let refund = refund.clone();
        async move {
            if cx.state("escalated").unwrap_or(false) {
                step.tool(&refund)
            } else {
                step
            }
        }
    });
```

Changing the tools or instructions mid-session invalidates a provider's prompt cache. `kit::system_delta()` avoids that for instructions; see [system prompts](system-prompts.md).

### Answer a command without the model

```rust
let agent = Agent::new("…").on(|e: hook::Input, cx| async move {
    if e.text.trim() != "/budget" {
        return Some(e);
    }
    let spent: u64 = cx.state("spent").unwrap_or(0);
    println!("spent so far: {spent} tokens");
    None
});
```

### A context meter

```rust
let agent = Agent::new("…").on(|e: hook::StepEnd, _cx| async move {
    if let Some(window) = e.context_window {
        eprintln!("[context {}/{window} tokens]", e.context_tokens);
    }
});
```

### Review each turn with another agent

A hook can start another agent. Here a reviewer reads each reply in a child session, and what it finds goes back to the writer, and the turn continues:

```rust
let reviewer = Agent::new("Review the answer. Reply with the fixes to make, or 'none'.").name("reviewer");
let agent = Agent::new("…").on(move |e: hook::TurnEnd, cx| {
    let reviewer = reviewer.clone();
    async move {
        if cx.lineage().is_some() {
            return hook::Next::Done; // a child reviews nothing
        }
        let Ok(turn) = cx.child(&reviewer, SessionId::new()).prompt(e.message.text()).await else {
            return hook::Next::Done;
        };
        match turn.wait().await {
            Ok(TurnOutcome::Replied(review)) if review.text.trim() != "none" => {
                hook::Next::Continue(review.text)
            }
            _ => hook::Next::Done,
        }
    }
});
```

The turn waits while the reviewer runs, and a reviewer that is never satisfied keeps it going: count the rounds in state, as `examples/review-hook.rs` does. What else to know before starting agents from hooks is in [Agents that start agents](child-agents.md#what-to-know-before-starting-children).

### Keep going until the tests pass

```rust
let agent = Agent::new("…").on(|e: hook::TurnEnd, cx| async move {
    let tries: u32 = cx.state("tries").unwrap_or(0);
    if tries < 3 && !tests_pass().await {
        cx.set_state("tries", tries + 1);
        return hook::Next::Continue("The tests still fail. Fix them.".into());
    }
    hook::Next::Done
});
```
