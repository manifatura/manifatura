# manifatura-core

[![crates.io](https://img.shields.io/crates/v/manifatura-core.svg)](https://crates.io/crates/manifatura-core)
[![docs.rs](https://img.shields.io/docsrs/manifatura-core)](https://docs.rs/manifatura-core)

The core of [manifatura](https://crates.io/crates/manifatura): the agent loop, fifteen typed hook points, sessions kept as an append-only tree, and the `Provider`, `Env` and `Store` traits that the other crates implement.

## Child sessions

A session can start another agent in a child session: the app with `Session::child`, a tool with `ToolCx::child`, a hook with `HookCx::child`. A child is an ordinary session whose header records where it comes from (`Lineage`), and it is aborted with the turn that started it.

```rust
let reviewer = Agent::new("Review the answer. Reply with the fixes to make, or 'none'.");
let agent = Agent::new("…").on(move |e: hook::TurnEnd, cx| {
    let reviewer = reviewer.clone();
    async move {
        if cx.lineage().is_some() {
            return hook::Next::Done; // children review nothing
        }
        match cx.child(&reviewer, SessionId::new()).prompt(e.message.text()).await {
            Ok(turn) => match turn.wait().await {
                Ok(TurnOutcome::Replied(r)) if r.text.trim() != "none" => {
                    hook::Next::Continue(r.text)
                }
                _ => hook::Next::Done,
            },
            Err(_) => hook::Next::Done,
        }
    }
});
```

The turn waits while the child runs, every child is stored, and its events go to its own subscribers. The guide, [Agents that start agents](https://github.com/manifatura/manifatura/blob/main/docs/child-agents.md), says what to keep in mind.

Most programs depend on [`manifatura`](https://crates.io/crates/manifatura) instead, which re-exports this crate at its root.

- [API reference](https://docs.rs/manifatura-core)
- Guide: [Agents and sessions](https://github.com/manifatura/manifatura/blob/main/docs/sessions.md)
- [manifatura's README](https://github.com/manifatura/manifatura#readme)

## Licence

Licensed under the [MIT licence](LICENSE).
