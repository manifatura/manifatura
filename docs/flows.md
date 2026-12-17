# Deterministic workflows (`manifatura-flow`)

`manifatura-flow` adds code-controlled, typed state-machine workflows (`Graph<S>`) on top of `manifatura-core` with zero changes to core.

Enable it with the `flow` feature on `manifatura`, or depend on `manifatura-flow` directly.

## A workflow run *is* a `Session`

`FlowRunner` persists workflow state `S` and its execution cursor in a coordinator `Session`'s `Record::State` (`flow.state`, `flow.cursor`) and appends a `Record::Custom("flow.step", ...)` record after each completed node.

Because everything rides on the session tree:
- **`Session::branch(entry)` rewinds both state and cursor** to any earlier `flow.step` entry—letting you replay from step 3 with updated code or a different model.
- **`agent_node` spawns deterministic child sessions** scoped to `(flow_session, node, transition, last_branch)`, so crashes and `manifatura-durable` suspensions reattach to the exact child session without duplicating work, while later loop iterations and rewound branches get fresh child sessions.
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
        writer,
        |_| "Summarize the release.".into(),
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
            s.checks = results;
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

## Single-shot structured routing (`model_node`)

For classification, extraction, or routing steps that do not need an agent loop, `.model_node::<T>(id, build_req, apply)` calls the runtime's `Provider` with `T`'s derived `JsonSchema` (`OutputFormat::JsonSchema`), parses `T`, and lets Rust choose the `Next` transition directly.

## Composing with `manifatura-durable`

Give the `Runtime` the runner `Actions::new(durable)`, and attach `durable.hooks()` and any `durable.gates(...)` to the runtime or to an `Agent` passed to `.agent_node(...)`. If that child agent suspends mid-turn (for example, waiting on `DurableApprovals`), `FlowRunner` returns `FlowOutcome::Suspended { suspended: FlowSuspended::Child { child_session, kind, data, .. }, .. }`. Once the child's wait is answered in the `Storage`, calling `runner.resume(&coord, None)` reattaches to `child_session`, resumes the child turn, applies its reply to `S`, and continues the workflow.
