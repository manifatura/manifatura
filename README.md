# manifatura

[![CI](https://github.com/manifatura/manifatura/actions/workflows/ci.yml/badge.svg)](https://github.com/manifatura/manifatura/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/manifatura.svg)](https://crates.io/crates/manifatura)
[![docs.rs](https://img.shields.io/docsrs/manifatura)](https://docs.rs/manifatura)

manifatura is a small Rust library for building agents into your own programs: a loop, typed hooks, and sessions kept as a tree. You bring the model, the UI and the policy; manifatura runs the loop between them and stays out of the way.

The loop decides nothing a hook could decide. Approvals, retries, step limits and compaction are hooks you add, and the ones in `kit` are plain functions you can read, copy or replace. Agents are Rust values built in your `main.rs`: there is no directory format, no server and no CLI of its own.

```rust
use manifatura::{Agent, Event, Runtime, SessionId, actions, kit, providers, tools};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let exec = tools::exec::Exec::new();
    let agent = Agent::new("You are a careful coding assistant.")
        .tools(tools::file_tools()) // read, grep, glob, apply_patch
        .tools(exec.tools())        // exec_command, write_stdin
        .hooks(exec.hooks())
        // Choices, not defaults: the loop has no step limit, retries nothing and words no failure.
        .hooks(kit::max_steps(50))
        .hooks(kit::retry())
        .hooks(kit::tool_failures());
    let rt = Runtime::builder()
        .provider(providers::from_env()?) // e.g. MANIFATURA_MODEL=llamacpp/qwen3.5-9b
        .env(tools::Local::new(".")?)
        .runner(
            actions::Actions::new()
                .authorize(actions::ask(["apply_patch", "exec_command", "write_stdin"]))
                .on_approval(approve),
        )
        .build();

    let session = rt.session(&agent, SessionId::new());
    let mut turn = session.prompt("Why does the build fail?").await?;
    while let Some(event) = turn.next_event().await {
        if let Event::TextDelta { text, .. } = event {
            print!("{text}");
        }
    }
    turn.wait().await?;
    Ok(())
}

/// Your UI: a terminal prompt, a button in a chat, a policy.
async fn approve(request: actions::Request) -> actions::Answer {
    println!("\nallowing {} {}", request.action.name, request.action.input);
    actions::Answer::Allow
}
```

## What's in it

- **[Typed hooks](docs/hooks.md)** at sixteen points in the loop: rewrite a tool call, continue unfinished calls, change the tools for the next model call, keep the turn going.
- **[Sessions as a tree](docs/sessions.md)**, in a store you choose: resume, branch from any entry, compact when you ask.
- **[Any model](docs/models.md)**: OpenAI, Anthropic, OpenRouter, llama.cpp and other OpenAI-compatible servers, or a `Provider` of your own.
- **[Tools](docs/tools.md)** for files and commands, your own from a closure, and MCP servers', all acting through an [`Env`](docs/environments.md): locally, in a sandbox or on another machine.
- **[Actions](docs/actions.md)**: each call authorized and kept in a journal, [approvals](docs/approvals.md) any client can answer, allow, ask and deny rules, and [durable execution](docs/durable.md) across restarts.
- **[`AGENTS.md` context](docs/system-prompts.md)** and **[Agent Skills](docs/skills.md)**.
- **[Agents that start agents](docs/child-agents.md)**: child sessions, and a `task` tool for subagents.

## Install

```sh
cargo add manifatura
cargo add tokio --features rt-multi-thread,macros
```

manifatura needs Rust 1.91 or newer; `Local` runs commands on Linux and macOS. Each block is behind a feature, listed on [docs.rs](https://docs.rs/manifatura). [Getting started](docs/getting-started.md) builds a first agent, and [`examples`](examples) has more.

## Crates

`manifatura` re-exports the crates below, each behind a feature. Each has its own version and changelog.

| Crate | Feature | What it does | Version |
| --- | --- | --- | --- |
| [`manifatura-core`](https://docs.rs/manifatura-core) | always | The agent loop, typed hooks, sessions as a tree, and the `Provider`, `Env` and `Store` traits | [![crates.io](https://img.shields.io/crates/v/manifatura-core.svg)](https://crates.io/crates/manifatura-core) |
| [`manifatura-actions`](https://docs.rs/manifatura-actions) | `actions`, on by default | Rules, approvals and the call journal | [![crates.io](https://img.shields.io/crates/v/manifatura-actions.svg)](https://crates.io/crates/manifatura-actions) |
| [`manifatura-kit`](https://docs.rs/manifatura-kit) | `kit`, on by default | Hook bundles: compaction, retries, step limits, subagents, a catalog of deferred tools | [![crates.io](https://img.shields.io/crates/v/manifatura-kit.svg)](https://crates.io/crates/manifatura-kit) |
| [`manifatura-tools`](https://docs.rs/manifatura-tools) | `tools`, on by default | File tools, commands, `web_fetch` and the local environment | [![crates.io](https://img.shields.io/crates/v/manifatura-tools.svg)](https://crates.io/crates/manifatura-tools) |
| [`manifatura-skills`](https://docs.rs/manifatura-skills) | `skills`, on by default | Agent Skills | [![crates.io](https://img.shields.io/crates/v/manifatura-skills.svg)](https://crates.io/crates/manifatura-skills) |
| [`manifatura-store`](https://docs.rs/manifatura-store) | `store-jsonl`, on by default | Sessions in JSON lines files | [![crates.io](https://img.shields.io/crates/v/manifatura-store.svg)](https://crates.io/crates/manifatura-store) |
| [`manifatura-providers`](https://docs.rs/manifatura-providers) | `providers-openai`, on by default; `providers-*` | OpenAI and compatible servers, Anthropic, Gemini and Vertex AI | [![crates.io](https://img.shields.io/crates/v/manifatura-providers.svg)](https://crates.io/crates/manifatura-providers) |
| [`manifatura-policy`](https://docs.rs/manifatura-policy) | `policy` | Allow, ask and deny rules | [![crates.io](https://img.shields.io/crates/v/manifatura-policy.svg)](https://crates.io/crates/manifatura-policy) |
| [`manifatura-durable`](https://docs.rs/manifatura-durable) | `durable` | Calls and approvals that survive a restart | [![crates.io](https://img.shields.io/crates/v/manifatura-durable.svg)](https://crates.io/crates/manifatura-durable) |
| [`manifatura-sandbox`](https://docs.rs/manifatura-sandbox) | `sandbox` | Commands confined by Seatbelt or bubblewrap | [![crates.io](https://img.shields.io/crates/v/manifatura-sandbox.svg)](https://crates.io/crates/manifatura-sandbox) |
| [`manifatura-snapshots`](https://docs.rs/manifatura-snapshots) | `snapshots` | The workspace's files as each turn found them, to restore | [![crates.io](https://img.shields.io/crates/v/manifatura-snapshots.svg)](https://crates.io/crates/manifatura-snapshots) |
| [`manifatura-mcp`](https://docs.rs/manifatura-mcp) | `mcp` | Tools from MCP servers | [![crates.io](https://img.shields.io/crates/v/manifatura-mcp.svg)](https://crates.io/crates/manifatura-mcp) |
| [`manifatura-auth`](https://docs.rs/manifatura-auth) | `auth` | Signing in to model vendors | [![crates.io](https://img.shields.io/crates/v/manifatura-auth.svg)](https://crates.io/crates/manifatura-auth) |
| [`manifatura-testing`](https://docs.rs/manifatura-testing) | `testing` | A scripted provider, and checks for your own stores, envs and runners | [![crates.io](https://img.shields.io/crates/v/manifatura-testing.svg)](https://crates.io/crates/manifatura-testing) |

## Documentation

- [Getting started](docs/getting-started.md), and [Philosophy](docs/philosophy.md): what the core is, and how to tell where a change belongs
- Guides: [sessions](docs/sessions.md), [hooks](docs/hooks.md), [tools](docs/tools.md), [environments](docs/environments.md), [actions](docs/actions.md), [approvals](docs/approvals.md), [durable execution](docs/durable.md), [models](docs/models.md), [system prompts](docs/system-prompts.md), [skills](docs/skills.md), [child agents](docs/child-agents.md)
- [API reference](https://docs.rs/manifatura) on docs.rs

## Status

manifatura is young: 0.x releases may change the API. Sessions survive restarts, and core provides re-entrant turn boundaries (`Session::resume`, `ToolFailure::Suspended`, `hook::UnfinishedCalls`) for durable execution crates built on top.

## Used by

- [rustling](https://github.com/onatm/rustling): an inference engine for Apple silicon whose `chat` command is a manifatura agent, with the model running in the same process.

## Acknowledgements

manifatura borrows freely from [pi](https://github.com/badlogic/pi-mono) (the loop, the session tree and its compaction rules), [Flue](https://github.com/withastro/flue) (a narrow environment for tools) and [eve](https://github.com/vercel/eve) (the event names and the deferred tool catalog).

## Licence

Licensed under the [MIT licence](LICENSE). Unless you state otherwise, any contribution you submit for inclusion in this project is licensed as above, without any additional terms or conditions.
