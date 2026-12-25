# Agents that start agents

An agent can hand work to another agent, which works in a session of its own, a child. The core gives every app, tool and hook a way to start one; the `task` tool in `kit` builds on it to let the model delegate.

## Child sessions

A child is an ordinary session, prompted, subscribed to and reopened like any other, in the same runtime and store as the session that started it:

| From | Call | Its `Origin` |
| --- | --- | --- |
| The app | `session.child(&agent, id).await?` | `Origin::App` |
| A tool | `cx.child(&agent, id)` on its `ToolCx` | `Origin::Tool { call }` |
| A hook | `cx.child(&agent, id)` on its `HookCx` | `Origin::Hook` |

Its id is its parent's, a dot, the agent's name and a few random characters (`1a2b…-c3d4.explore-9f8e7d6c`). Its header records its `Lineage`: the parent, the top-level session it descends from (`root`), how deep it is (`depth`, 1 for a child of a top-level session), what started it (`origin`) and in which of the parent's turns (`turn`). `lineage()` on a `Session`, a `HookCx` or a `ToolCx` reads it, `root()` gives the top-level session, `SessionMeta::lineage` has it for every session a store lists, and `manifatura::lineage(&entries)` reads it from a session's entries. A child started from a tool or a hook is aborted with the turn that started it.

```rust
// From the app: an explorer answers one question, outside the conversation.
let explore = Agent::new("Answer one question about the code.").name("explore");
let outcome = session.child(&explore, SessionId::new()).await?.prompt(question).await?.wait().await?;

// From a tool: the same, with the call's abort and lineage.
let ask = Tool::new("ask_expert", "Ask an expert one question.").run(move |q: Question, cx: ToolCx| {
    let expert = expert.clone();
    async move {
        let id = SessionId::from(format!("{}.{}", cx.session_id(), cx.call_id()));
        let reply = cx.child(&expert, id).prompt(q.text).await?.wait().await?.into_reply();
        Ok(reply.map(|r| r.text).unwrap_or_default())
    }
});
```

From a hook, a child can review a turn, map a repository before the first prompt, or check a change before it is applied. The [hooks guide](hooks.md#review-each-turn-with-another-agent) has a reviewer that runs at the end of each turn, and `examples/review-hook.rs` runs one.

### What to know before starting children

The core decides nothing about children beyond the above:

- **The parent waits for what it awaits.** A tool or hook that waits for a child's reply holds the parent's turn at that point: a review at `TurnEnd` is meant to, a child started at every `Step` slows each one. To let the turn go on, start the child with `tokio::spawn` and report back through state, a note or a steer, or not at all.
- **Every child is stored.** Children are sessions in the store like any other. Lineage tells them apart: `SessionMeta::lineage` is `None` for a top-level session, so a session picker can leave children out or show them under their parent.
- **Events stay with each session.** A child's events go to its own subscribers, not its parent's: subscribe to the child to show what it does.
- **Depth is yours to limit.** A child runs its agent's hooks. A hook that starts children, on an agent its children run too, starts them in its children as well: check `cx.lineage()` (whether there is one, or its `depth`) before starting another. The `task` tool has its own limit, `max_depth`.
- **Snapshots are the parent's.** With the `snapshots` feature, a child's turns take no snapshots: it works in its parent's files.

## Subagents and the task tool

A subagent is an agent that another agent's model hands a self-contained task to. It works in a child session and only its final reply comes back, so what it reads, runs and tries along the way stays out of the caller's context. Use one to answer a question that takes many searches and reads, or to carry out one well-defined part of a larger change. `manifatura::kit::task` gives the model a `task` tool that starts one.

### Defining subagents

A `Subagent` has a name and a description the caller's model chooses by. It runs the calling session's own agent, a fork, unless `agent` gives a function that builds its agent from that one when each task starts:

```rust
use manifatura::kit::agents::keep_tools;
use manifatura::kit::task::{Subagent, Task, budget};

// A fork: the calling session's own agent, with a brief before the task.
let worker = Subagent::new("worker", "Carries out one well-defined part of a change.")
    .agent(|parent| parent.hooks(budget(40)))
    .brief("You are doing one part of a larger change for another agent. Do only your part, then say what you changed.");

// The parent's env and hooks, with instructions of its own, only the tools it needs and a
// smaller model.
let researcher = Subagent::new("researcher", "Gathers evidence for one question.").agent(|parent| {
    keep_tools(parent, Some(&["read".into(), "mcp__docs__*".into()]))
        .with_instructions(RESEARCHER)
        .model("anthropic/claude-haiku-5-5")
});

// An agent of its own, which ignores the parent: its own tools, hooks and env.
let reviewer_agent = Agent::new(REVIEWER).tools(review_tools).env(review_sandbox);
let reviewer = Subagent::new("reviewer", "Reviews a change for bugs and reports them with path:line.")
    .agent(move |_| reviewer_agent.clone());

tools.push(Task::new([reviewer, researcher, worker]).tool());
```

The function gets the calling session's agent as the session runs it at that moment: its instructions, its tools (servers connected since included), its hooks and its env, on the model and effort the session uses now, including a change made with `Session::set_model` or `set_reasoning`. What it returns is the child, named after the subagent. So the child takes what the function starts from:

- **Without `agent`** it runs the parent's own agent, a fork. Its requests start with the same system prompt and tool declarations as the parent's, so a provider that caches processed prompts serves the child from the parent's cache. The brief tells it its role; it goes before the task in the child's first message.
- **Starting from `parent`** keeps the parent's env and hooks (approvals and all), and changes what the child needs with `Agent`'s own builders: `with_instructions`, `model`, `reasoning`, `hooks`, `without_tool`, or `keep_tools`, which keeps the tools some pattern names. A pattern names a tool by the name the model calls it or, for a tool from an MCP server, as `mcp__<server>__<tool>`, with `*` matching any run of characters (`actions::tool_matches`). A tool left out is never offered to the child, not refused when called.
- **Ignoring it** (`move |_| agent.clone()`) runs an agent of its own, in its own env, or the parent's when it sets none (its runner too), under its own hooks only. Hooks that every session must get, such as a policy, limits or telemetry, belong on the runtime (`Runtime::builder().hooks(…)`), so they reach every child whatever its function does.

A session that moves, such as from a laptop to a server, gets subagents that follow it: each task builds its child from the agent the session runs where it is then.

A subagent can also be written as Markdown, the same way as a [skill](skills.md), as a `kit::agents::Definition`: frontmatter with a `name`, a `description` and optionally `tools`, `fork`, `agents_md`, `model`, `effort`, `max_steps` and `rules`, then the body; any other key is an error. `Definition::agent(parent)` builds the agent it describes from the parent's: the body as its instructions and, given `tools`, only the tools those patterns name; with `fork: true`, the parent's own agent. `model`, `effort` and `max_steps` (as `budget`) apply either way. `tools` and `agents_md` are errors with `fork`, since a fork has its parent's prompt and tools. `Subagent::from_definition` makes it a subagent, with a fork's body as its brief. `agents_md` (default `true`) is for a host that builds the instructions itself, saying whether to include its project instructions: it replaces the agent with `.agent(…)`, starting from `def.agent(parent)`.

```markdown
---
name: explore
description: Answers one question about the code by searching and reading it.
rules:
  deny: ["mcp__github__*"]
---
You are exploring the code for another agent. Report what you found with path:line.
```

`rules` is passed through as written (`Definition::rules`) for the host to apply to that subagent, such as with `manifatura-policy`'s agent rules, which apply in sessions whose agent has the subagent's name.

```rust
let def = manifatura::kit::agents::Definition::parse(include_str!("agents/explore.md"))?;
let explore = Subagent::from_definition(def);
```

### The task tool

`Task::tool()` is the `task` tool. Its description lists the subagents, and its input is:

| Field | |
| --- | --- |
| `agent` | The subagent's name, an enum of them |
| `prompt` | The complete task |
| `description` | A few words on the task, for the user; optional |

The child does not see the caller's conversation, so the tool's description tells the model to put everything the child needs in the prompt. Its guideline, which [`SystemPrompt::tools`](system-prompts.md) adds to the prompt, says when to delegate. Several task calls in one reply run in parallel; `Task::sequential()` runs them one after another, for a provider that serves one request at a time.

The result is the child's last reply, cut at 16 KB (`max_result_bytes`). A child that fails, for example by running out of steps, returns an error with its last reply, so the caller can decide what to do next. The tool [keeps its results](tools.md#flags): compaction leaves reports whole.

### A subagent's session

Each call opens a child session (`ToolCx::child`), named after the subagent, with `Origin::Tool` and the call's id in its lineage, which `manifatura::lineage(&entries)` reads.

Aborting the caller's turn aborts the child.

### Starting one from the app

An app can start a subagent itself, for example from a `/explore` command, without waiting for the model to choose it:

```rust
let report = task.run(&session, "explore", question, &abort, |line| show(line)).await;
```

`run` does what a task call does, as a child of `session` (`Origin::App`): the same child session, shared approvals and depth, `on_event`, and the lines a task call logs go to the closure. `session` must be idle. The result is what the task call would have returned; nothing is added to the parent's conversation, so the app decides how the parent hears of it, such as by sending the report with the user's next prompt.

### Nesting

A child built from its parent has the `task` tool too. `Task::max_depth(n)` says how deep subagents nest: at depth `n` a task call is refused with "do this task yourself". The default, 1, lets only top-level sessions start subagents. The depth is the child's lineage's; a hook in the child reads its subagent's name with `cx.agent_name()` and the top-level session with `cx.root()`, for hooks that treat a whole tree of sessions alike.

### Limiting what a child may do

What a child may call is decided by its hooks, as for any session. With `manifatura-policy`, rules under `[agents.<name>]` apply only in that subagent's sessions, so a `deny` there refuses a tool to the child alone, and the policy's `session_tree(|cx| cx.root().to_string())` lets children share "always" answers with their parent and siblings. The child is still offered its agent's tools; to keep some out of its prompt, give it only the tools it needs (`tools` patterns, `keep_tools` or `without_tool` in `agent`, or an agent of its own), and to keep what it runs contained, an environment of its own, such as a read-only sandbox.

### Step limits

A child has no step limit of its own, as for any session: it runs until the model finishes, a hook stops it, or it is aborted. `task::budget(n)`, added to its agent (`.agent(|parent| parent.hooks(budget(40)))`) or by a definition's `max_steps`, caps it at `n` model calls (`kit::MaxSteps`) and keeps the last of them for its reply:

- From halfway on, each request ends with a note saying which step it is (`Step 11 of 20. Keep the last step for your reply.`).
- On step `n` the request asks for no tool calls (`ToolChoice::Off`), with the tools still declared, and ends with a note telling the child to write its reply from what it has found and say what it did not get to.

So a child that runs out of steps still reports, instead of stopping mid-search. The child's session keeps the notes, so each request only adds to the one before; the parent never sees them. A provider that cannot keep the model from calling tools may still get a call on the last step; the turn then ends without a reply, and the task returns an error with the child's last text.

### Approvals and state

A child's tool calls go through the runtime's `Actions` and its agent's hooks, so rules ask about them as they do for the caller. State keys starting with `approval.` are shared: they are copied into the child when it starts, and what the child sets of them is copied back when it ends. An "always" answer given to the parent therefore holds in the child, and one given to the child holds afterwards in the parent. `Task::share_state(prefixes)` chooses other prefixes, or none.

### Showing what a child does

Each tool call the child starts appears in the caller's events as an `action.log` line under the task call, such as `grep {"pattern":"fn main"}`. For more, `Task::on_event(f)` calls `f` with every event of every child, along with the parent's id, the task call's id, the subagent's name and the child's id.
