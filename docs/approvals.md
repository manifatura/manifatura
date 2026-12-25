# Approvals

An approval is a question to a person before an action happens: a tool call, or anything else the app asks about, such as a connection to a host ([`Authorize`](actions.md#authorize)). `actions::ask` asks through a callback, for an app where the question and the answer happen in one place ([hooks](hooks.md#ask-before-a-tool-runs)). This guide covers the two pieces for the rest: `actions::Approvals`, pending requests any client can answer, and `manifatura-policy`, rules deciding which calls ask at all.

The hooks that ask about tool calls answer `actions::Authorize`, which `actions::Actions`, the runtime's tool runner, asks before each call runs. Without it they would never be asked, so they stop the turn (`Error::Stopped`, kind `no_actions_runner`) instead.

## Pending requests

`Approvals` keeps each question as a request with an id. A hook asks and waits; clients see requests as they come and answer them by id. The first answer wins, so several clients (a terminal, a web page, a second person) can show the same question.

```rust
use manifatura::actions::{Actions, Answer, ApprovalEvent, Approvals, MemoryJournal, call_scope};

let approvals = Approvals::new();
let exec = tools::exec::Exec::new();
let agent = Agent::new("…")
    .tools(exec.tools())
    .hooks(exec.hooks())
    .hooks(approvals.ask_by(|_| true, call_scope));
let rt = Runtime::builder().provider(provider).runner(Actions::new().journal(MemoryJournal::new())).build();

// In a client: what waits now, and what happens from that moment, with nothing missed or
// seen twice. After falling behind the events (`Lagged`), call `watch` again.
let (pending, mut events) = approvals.watch();
for r in pending { show(&r); }
while let Ok(e) = events.recv().await {
    match e {
        ApprovalEvent::Requested(r) => show(&r),   // replaces a request with the same id
        ApprovalEvent::Answered { id, .. } | ApprovalEvent::Cancelled { id, .. } => hide(&id),
        _ => {}
    }
}
approvals.answer(&id, Answer::Allow); // when the person chooses
```

A `Request` carries the session, its `root` (the top-level session, when a [subagent](child-agents.md) asks: a client showing a task filters on it), when it was `asked_ms`, the `Action` asked about, its `scope` (what "always" allows for the rest of the session), an optional `reason` (why it asks), the `grants` it offers (what "allow and remember" keeps beyond the session) and its `places` (where it may be kept, to choose from; empty when there is one). An `Action` is a tool call (`Action::from(&call)`, with its `call_id`) or one the app names (`Action::new("connect", input)`), with an optional `summary` to show and the `grants` the code asking proposes, such as the host. The answers:

| Answer | Means |
| --- | --- |
| `Allow` | This call. |
| `AllowAlways` | This call, and later ones in the same scope, for the rest of the session. |
| `AllowAndRemember` | This call, and the grants the request offers (rules), from now on, kept in the first of its places; where it offers nothing, as `AllowAlways`. |
| `AllowAndRememberIn(place)` | As `AllowAndRemember`, kept in the named one of the request's places. |
| `Deny(reason)` | Refuse it; the reason goes back to the model. |

When whatever asked goes away unanswered (its turn aborted, its session closed, its call dropped), the request is cancelled. An abort isn't an answer: `Actions` stops waiting and the call, which never ran, is `ToolFailure::Interrupted`. Requests live in memory: a process that stops leaves none, and the turns that waited are interrupted. Each answer is recorded in the session as a custom `approval` record, which the model never sees. "Always" answers live in session state under `approval.`, which [subagents](child-agents.md#approvals-and-state) share with their parent.

## Policy

The `policy` feature (the `manifatura-policy` crate) decides which actions happen, which ask and which are refused, from rules. An action is a tool call, or anything a tool asks to authorize ([`Authorize`](actions.md#authorize)), such as a connection to a host:

```toml
allow = ["exec_command(git commit)", "web_fetch(*.rust-lang.org)", "mcp__exa__*"]
ask = ["mcp__github__*"]
deny = ["exec_command(git push --force)", "exec_command(rm -rf)"]

[agents.reviewer]
deny = ["mcp__github__*"]
```

A rule names an action (`*` matches any run of characters) and, optionally, a pattern for the resources it acts on, in parentheses. A tool call is the action its tool names; a tool from an MCP server also goes by `mcp__<server>__<tool>` (`actions::tool_alias`; `Policy::tool_alias` gives another). What an action's resources are, and how a pattern matches one, is up to `Policy::resources(action, resources)`:

| `Resources` | Reads | Matches | Grant |
| --- | --- | --- | --- |
| `shell(field)` | the simple commands of the shell line in `field` | the words a command starts with: `git commit` | the program, with its subcommand; none for `rm`, `sudo`, `bash`, `python`, `curl`, … |
| `glob(field)` | the path in `field` | a glob: `*` and `?` in one segment, `**` across: `src/**/*.rs` | the path |
| `host(field)` | the host of the URL in `field` | the host, `*.github.com` for its subdomains, or `*` | the host |
| `new(read, matches)` | what `read` returns, `None` when it cannot tell | what `matches(pattern, resource)` says | `.grant(f)`, or none |

`exec_command` reads `shell("cmd")` unless set otherwise. A command line is split with tree-sitter-bash into the simple commands it runs, through `&&`, pipes, subshells, conditionals and loops, without wrappers such as `timeout` or `VAR=value`. An action may have several resources, as a line runs several commands, and each is checked:

1. A `deny` rule matching the action or any of its resources, even a command inside `$(…)`, denies.
2. Otherwise a guard (`Policy::guard`) that picks the action asks.
3. Otherwise an `ask` rule asks.
4. An `allow` rule for the whole action allows. Otherwise every resource must be allowed by a rule, and all of them must have been read: a line holding a command substitution, a function or a program named by a variable, or a fetch whose URL has no host, is never allowed by its resources.
5. Otherwise the defaults decide, in the order given, then the overall default (ask, unless set).

A rule with a pattern never matches an action whose resources the policy does not read. The policy knows nothing of what a tool or command does: what an agent may do is the tools it has, the environment they run in, and these rules.

Rules can come from several sources, such as a user's config file and a project's: `Policy::rules(source, &rules)` keeps where each came from, and every source's rules are checked together in that order, so a `deny` in one beats an `allow` in another and an `allow` never carves an exception out of a `deny`. `Rules::restrictions` keeps only `ask` and `deny`, for a source that may not allow, and `Rules::allows` lists the `allow` rules it left out.

Rules under `[agents.<name>]` apply only in sessions of the agent with that name (`Agent::name`); the rest apply to every agent. `Policy::decide` takes the `Action` and a `Context`: the session and the agent. The functions given to `when`, `when_named`, `guard` and `limit` take the action and that `Context`.

`Policy::guard(name, when)` is for actions too dangerous to allow by rule, such as deleting a tree of files. Only a `deny` rule decides before a guard, so no `allow` rule or default lets a guarded action happen unasked. Its question gives `name` as the reason and offers no grant, since none could allow the action; "always" still holds for the same action in the session, as for any question. `Verdict::guard` names the guard that asked, and `Policy::guards` lists them.

```rust
let policy = Policy::new()
    .guard("it deletes files recursively", |action, _| deletes_tree(action))
    .default_for("exec_command", Effect::Allow)
    .default(Effect::Ask);
```

`Policy::limit(source, when)` keeps one source's `allow` rules from applying to the actions `when` picks, while its `ask` and `deny` rules still do: a project's rules may allow commands in a sandbox but not let them out of it. `Policy::remove_source` drops a source's rules from a policy in use, and `Policy::replace_source` swaps them for others at once, as when a source is trusted or no longer is.

`Policy::session_tree` names the tree of sessions an "always" answer holds in, such as a session and its children (`|cx| cx.root().to_string()`, [`HookCx::root`](child-agents.md#child-sessions)). `Policy::denies_tool` says whether a `deny` rule refuses every call of a tool, and `Policy::hide_denied` is a `Step` hook that leaves such tools out of every model call, worked out again at each step so a rule added or removed mid-session counts at the next call; a rule with a pattern hides nothing. Register it after the hooks that add tools and before `kit::catalog`, so a hidden deferred tool cannot be found or run either. The call is still checked when made: hiding is not the guarantee. A request names the agent acting (`Request::agent`).

```rust
use manifatura::actions::{Actions, MemoryJournal};
use manifatura::policy::{Effect, Policy, Resources, Rules};

let rules: Rules = toml::from_str(&std::fs::read_to_string(".myapp/rules.toml")?)?;
let policy = Policy::new()
    .rules(".myapp/rules.toml", &rules)?
    .resources("web_fetch", Resources::host("url"))
    .when(|a, _| manifatura::tools::exec::is_escalation(&a.name, &a.input), Effect::Ask)
    .default_for("exec_command", Effect::Allow)   // sandboxed: no need to ask
    .default_for("read", Effect::Allow)
    .default(Effect::Ask)
    .grant_in("in this project", ".myapp/rules.toml")
    .grant_in("everywhere", "~/.myapp/rules.toml")
    .on_grant(|rule, place| save_rule(rule, place)); // keep what "allow and remember" adds
let agent = Agent::new("…")
    .hooks(policy.hide_denied())
    // Every call, and every redirect `web_fetch` asks about, decided as a fetch of where it goes.
    .hooks(policy.hooks(&approvals));
let rt = Runtime::builder().provider(provider).runner(Actions::new().journal(MemoryJournal::new())).build();
```

`Policy::hooks` runs the policy as an `actions::Authorize` hook, for every action `Actions` asks about: each tool call, named by its tool with its alias, and what a tool asks about while it runs (`actions::authorize`). It asks through `Approvals`. A question about an action with resources offers grants, the rules that would allow it next time, one per resource not yet allowed (`exec_command(git add), exec_command(git commit)`; `web_fetch(docs.rs)`), and none when any of them has no grant or they could not all be read. The code asking may propose its own (`Action::grant`, such as `*.github.com` for a fetch from `api.github.com`), offered when they cover every such resource. The reason shown is the action's `justification` field when it has one (as an `exec_command` asking to leave the sandbox does), or the guard or rule that asks. A denial or a question names the rule, with its agent and source. A grant kept in one session holds in every session sharing the policy. With `Policy::grant_in(place, source)`, a question offers each place to keep grants in, the first by default, and `on_grant` hears the rule and the place chosen. A grant kept in a place joins as its source at once, limits included, and a place whose source a `limit` keeps from allowing the action is not offered for it. An action without resources offers no grant, unless `Policy::grant_whole` picks it: then one that asks with no rule deciding it offers a rule for the whole action, by its alias. "Always" holds for the same input of an action with resources, and for the whole action otherwise. `Policy::defaults` lists the defaults named with `Policy::when_named` or `Policy::default_for`, with the overall default last.

### Why an action was allowed

Each time the policy decides an action, it runs a hook event, `policy::Decided`, before the action goes ahead or is refused and before anyone is asked. It carries the `Action`, the `Verdict` (the effect, with the rule or guard behind it, or neither when a default decided) and `always`, when an earlier "always" covers an action that would ask. `Verdict::resources` gives the rule for each resource, so a line running two commands names both. Every hook for it is awaited, and with none the policy works as it does without it.

`Policy::record_decisions(which)` keeps the decisions `which` picks as custom `policy` records in the session, beside the `approval` records that keep the answers; the call's id ties the two:

```rust
use manifatura::policy::Effect;

let agent = agent
    .hooks(policy.hooks(&approvals))
    // What ran without anyone being asked.
    .hooks(policy.record_decisions(|d| d.always || d.verdict.effect == Effect::Allow));
```

A session saves its records once the batch of calls is over, so a crash in between can lose them. An audit that must not miss one writes it from a `Decided` hook, which finishes before the action runs. A decision is the policy's own conclusion: another `Authorize` hook may still refuse an action it allows.

An app that calls `Policy::decide` in a [durable gate](durable.md) doesn't use `Policy::hooks`. `Policy::report` runs `Decided` for it and allows every action, leaving the answer to the gate. Register it before the gates, since the first hook that refuses or suspends ends the question:

```rust
let agent = agent
    .hooks(policy.report())
    .hooks(durable.gates([policy_gate(policy.clone())]));   // your gate, on `Policy::decide`
```

Rules are not a security boundary: a program can be renamed or reached through a script. Keep commands in a [sandbox](tools.md#a-sandbox) and let rules decide what may leave it.
