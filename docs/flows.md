# Deterministic workflows (`manifatura-flow`)

`manifatura-flow` adds code-controlled, typed state-machine workflows (`Graph<S>`) on top of `manifatura-core` with zero changes to core.

Enable it with the `flow` feature on `manifatura`, or depend on `manifatura-flow` directly.

## A workflow run *is* a `Session`

`FlowRunner` keeps a run as custom records in a coordinator `Session`: `flow.start` with the initial state, `flow.step` after each completed node, and `flow.suspended` when it pauses. A step is one record holding both the transition and what the node changed in `S`, so a crash can't keep one without the other.

A step stores only the top-level fields of `S` that changed (a state that is no JSON object is stored whole). A field that changes at every step is still stored at every step: keep long text and histories in a child session or your own storage, and their ids in `S`.

A session can hold several runs, one after another. Each `run` starts at the entry node with the state you give it, and its agents start with no memory of earlier runs. For a conversation, prompt one session instead: the loop and its hooks already are the workflow.

Because everything rides on the session tree:
- **`Session::branch(entry)` rewinds both state and cursor** to any earlier `flow.step` entry—letting you replay from step 3 with updated code or a different model.
- **`agent_node` spawns deterministic child sessions** scoped to `(flow_session, node, run, transition, last_branch)`, so crashes and `manifatura-durable` suspensions reattach to the exact child session without duplicating work, while later runs, loop iterations and rewound branches get fresh child sessions.
- **`Session::watch()` streams live workflow progress** through the exact same API as regular sessions.

## Building and running a `Graph<S>`

```rust
use manifatura::{Agent, Runtime, SessionId};
use manifatura::flow::{Branch, FlowOutcome, FlowRunner, Graph, Next};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Pipeline {
    draft: String,
    checks: Vec<String>,
    approved: bool,
}

let writer = Agent::new("Write a short summary.").name("writer");

let flow = Graph::<Pipeline>::new("write")
    .agent_node(
        "write",
        move |_| writer.clone(),
        |_| "Summarize the release.",
        |s, reply| {
            s.draft = reply.text;
            Ok(Next::goto("checks"))
        },
    )
    .parallel(
        "checks",
        vec![
            Branch::new("len", |_cx, s: Pipeline| async move {
                Ok(format!("chars={}", s.draft.len()))
            }),
            Branch::new("non_empty", |_cx, s: Pipeline| async move {
                Ok(format!("non_empty={}", !s.draft.is_empty()))
            }),
        ],
        |s, results| {
            s.checks = results.into_iter().collect::<Result<_, _>>()?;
            Ok(Next::goto("approve"))
        },
    )
    .wait_node(
        "approve",
        |s| ("publish_gate".into(), serde_json::json!({ "draft": s.draft })),
        |s, input| {
            s.approved = input["ok"].as_bool().unwrap_or(false);
            Ok(Next::End)
        },
    )
    .build()?;

let coord = rt.session(&Agent::new("flow"), SessionId::from("release-1"));
let runner = FlowRunner::new(flow).max_transitions(20);

match runner.run(&coord, Pipeline::default()).await? {
    FlowOutcome::Completed(state) => println!("done: {state:?}"),
    FlowOutcome::Suspended { suspended, .. } => {
        // Process can exit; later reopen `coord` and call `runner.resume(&coord, Some(payload))`.
        println!("paused: {suspended:?}");
    }
}
```

## What an agent node knows

`agent_node` makes its agent from the state, so instructions, model and tools can follow it. The agent runs in a child session, which starts empty: what it should know goes in its prompt. Give it a conversation as messages with `Prompt::after`:

```rust
.agent_node(
    "reply",
    |s: &Support| Agent::new(format!("Answer in {}.", s.language)),
    |s| Prompt::from(s.question.clone()).after(s.conversation.clone()),
    |s, reply| { s.answer = reply.text; Ok(Next::End) },
)
```

To show what a node writes as it writes it, follow its session: `FlowRunner::on_child` gives the app each child as it opens, before it is prompted.

## Stopping a run

Dropping the future `run` or `resume` returned aborts the child turn it waits for, so a client that goes away leaves no model call or tool running. `resume` continues the run; a reply the abort cut short is asked for again.

## When a branch fails

`parallel` runs every branch to its end and gives `join` each result, in branch order. `join` decides what a failure means: keep what the others found, or fail the node with `results.into_iter().collect::<Result<Vec<_>, _>>()?`.

## Single-shot structured routing (`model_node`)

For classification, extraction, or routing steps that do not need an agent loop, `.model_node::<T>(id, build_req, apply)` makes one model call with `T`'s derived `JsonSchema` (`OutputFormat::JsonSchema`), parses `T`, and lets Rust choose the `Next` transition directly. The call is the turn of a child session without tools, so the runtime's hooks (retries, budgets, tracing) see it like any other and its usage is recorded. Resuming after a reply that did not parse asks the model again.

## Composing with `manifatura-durable`

Give the `Runtime` the runner `Actions::new(durable)`, and attach `durable.hooks()` and any `durable.gates(...)` to the runtime or to an `Agent` passed to `.agent_node(...)`. If that child agent suspends mid-turn (for example, waiting on `DurableApprovals`), `FlowRunner` returns `FlowOutcome::Suspended { suspended: FlowSuspended::Child { child_session, kind, data, .. }, .. }`. Once the child's wait is answered in the `Storage`, calling `runner.resume(&coord, None)` reattaches to `child_session`, resumes the child turn, applies its reply to `S`, and continues the workflow.
