# Philosophy

manifatura is a loop, and the points where the outside world plugs into it. The loop runs steps between durable boundaries—sending a prompt to a model, running the tools it calls, giving back their results and repeating until the model is done, recording everything as entries of a session—and a turn may stop at any boundary and continue later in another process. The points are a few traits (`Provider`, `Env`, `Store`, `Tool`) and hooks. Whatever is neither the loop nor one of these points is not core.

## Facts out, hooks decide

Core reports what happened and leaves what to do about it to the app:

- a tool that fails gives a `ToolFailure`, not a sentence;
- a failed model call reaches a `ModelError` hook, and only a hook retries it (`kit::retry()`);
- tokens are estimated by the agent's `Estimator`, or not at all;
- a compactor's summary reaches the model as the compactor wrote it.

Core has no defaults, no fixed caps and no retries. A limit is a decision, so it is a hook: a hook counts what it likes and ends the turn with `HookCx::stop`, as `kit::max_steps` does. Core keeps only what nothing outside the loop can do, and only when the app asks: `abort_grace`, because only the loop can drop a tool that won't stop.

## Core speaks to no one

Core writes no text the model reads, no text a person reads, and no wire format. Hooks word things for the model, apps word them for people, and `manifatura-wire` carries sessions between processes. Core's events describe the loop in its own terms, and a client maps them to its own.

## Events go to hooks, strategies are traits

When the loop announces something, it runs hooks: every point an app may watch or change is a hook event. When the loop needs something done, it calls a trait: `Provider` answers, `Env` acts, `Store` keeps, `Tool` does the work, `ToolRunner` runs each call, `Estimator` counts. There is no third way to extend it.

## Kit is an app

`kit`, `tools`, `policy`, `skills` and `mcp` are built only on what any app can use. Anything in them could live in your own crate, and a part of them that needed more would show that core lacks a mechanism, not that kit deserves an exception. Unlike core, they ship ready-made policy, such as how long `exec_command` waits or how many commands a session keeps. That policy has defaults, and you can replace it.

## Unseen until used

An app that doesn't use a feature never sees it. Providers, tools and integrations sit behind features. App history and annotations ride on a session as custom records, not new fields; mutable or cross-session operational state (queues, leases, timers, mid-batch checkpoints) belongs in its own trait/store outside core. Test helpers are a crate of their own, `manifatura-testing`, built like kit on the public traits.

## Contracts you can run

Each trait's docs are its contract, and `manifatura-testing` checks them: `EnvChecks` and `StoreChecks` run every promise against an implementation, in this repository or in yours. A promise added to a trait gets a check with it.

## Compose, don't configure

Behaviour comes from putting pieces together, not from settings: `Sandbox<Local>` wraps an env, a policy is a set of hooks, a subagent is a session started by a tool, and `Hooks` bundles merge.

## Rust's own shapes

An outcome is a `Result`: a turn ends in `Ok(TurnOutcome)` (`Replied` or `Suspended`) or in `Err(Error)` for actual failures and aborts, and a tool call in its result or a `ToolFailure`. A cause is an enum variant with typed fields, such as `Error::Stopped { kind, data }`, so a caller matches on it instead of reading a string. Absence is an `Option`, never a flag beside the details it would explain. `Display` is a line for logs; what a person or the model reads is the app's to word.

## Testing a change against this

Every change answers these, and so does every earlier decision: one that fails them is reopened, not kept because it was made.

1. Is it a fact or a decision? A fact may go in core. A decision goes in a hook, with a ready-made one in kit.
2. Could it be built on the public API? Then it goes in kit, or in the app.
3. Would an app that doesn't use it notice it? Then it goes behind a feature or into a custom record.
4. Does a trait make a new promise? Then the conformance checks get a new check.
5. Does it put words in front of the model or a person? Then it doesn't go in core.
6. Does it report an outcome as a string, or as a flag beside an `Option`? Then it gets a type.
