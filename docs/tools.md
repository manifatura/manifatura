# Tools

No tool is built in to an agent: it has the tools it is given, its own or the basic ones in `manifatura::tools`, and a `Step` hook can change them before any model call.

## Your own tools

`Tool::new(name, description)` starts a tool; `run` finishes it with a typed closure:

```rust
use manifatura::{Json, Tool, ToolError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Deserialize, JsonSchema)]
struct Lookup {
    /// The order id, e.g. "A-1001".
    order_id: String,
}

#[derive(Serialize)]
struct Order {
    id: String,
    status: String,
}

let lookup = Tool::new("lookup_order", "Look up one order by id.")
    .guideline("Look orders up with `lookup_order`; never guess their status.")
    .run(|i: Lookup, _cx| async move {
        if i.order_id != "A-1001" {
            return Err(ToolError::msg(format!("no order {}", i.order_id)));
        }
        Ok(Json(Order { id: i.order_id, status: "delivered".into() }))
    });
```

- The input schema comes from `JsonSchema`, with subschemas inlined, which small models handle better than references. Doc comments on fields become their descriptions.
- The input is deserialised before the closure runs. A mismatch goes back to the model as an error it can fix.
- The closure returns `Result<T, ToolError>`, where `T` is a `String`, `&str`, `()`, a `serde_json::Value`, `Json(anything Serialize)` or a `ToolResult`. `?` works on any error type. A tool that wraps another returns what `inner.call(input, cx).await` gave, a `ToolOutcome`: its failures pass on as they are.
- `run_json(schema, closure)` takes a hand-written JSON Schema and a `serde_json::Value` input instead.

A finished `Tool` is a cheap handle: clone it into several agents.

### Text tools

Some input is text, not JSON: a patch, a script, a query. `run_text` makes a tool whose input the model writes as free text, and `grammar` can constrain it:

```rust
use manifatura::{Grammar, Tool};

let sql = Tool::new("query", "Run one read-only SQL query.")
    .grammar(Grammar::lark(r#"start: "SELECT " /[^;]+/"#))
    .run_text(|sql: String, _cx| async move { run_query(&sql).await });
```

OpenAI's Responses API offers it as a free-form tool: the model writes the text raw, and follows the grammar while it writes. Other providers offer an object with one string field, `input`, so the tool works with any model. Either way, hooks see the call as `{"input": "…"}`, and the closure gets the text. The grammar shapes what the model writes but is not checked again: a tool still checks its input. `Grammar::regex` takes a regular expression instead of Lark.

### A tool from a program

`ScriptTool` makes a tool of any executable and a JSON Schema. The input arrives on the program's stdin as JSON, its stdout is the result, and a non-zero exit is an error that includes stderr. It runs through the env, like `exec_command`:

```rust
use manifatura::tools::ScriptTool;
use serde_json::json;

let weather = ScriptTool::new(
    "weather",
    "The weather in a city now.",
    json!({ "type": "object", "properties": { "city": { "type": "string" } }, "required": ["city"] }),
    vec!["python3".into(), "tools/weather.py".into()],
)
.timeout(std::time::Duration::from_secs(30))
.build();
```

### What a tool can see

The closure's second argument is a `ToolCx`:

| Method | What it gives |
| --- | --- |
| `env()` | The environment to act in (below). |
| `state(key)`, `set_state(key, value)`, `clear_state(key)` | The session's state. |
| `log(text)` | A line shown live as `action.log`, not sent to the model. |
| `abort()` | Fires when the turn is aborted: long work should stop. With `Agent::abort_grace` set, a call still running after it is dropped and ends with `ToolFailure::Interrupted`. |
| `call_id()`, `session_id()`, `runtime()` | Where the call comes from. |
| `message_entry()` | The entry of the assistant message the call came from: with `call_id()`, it tells one batch of calls from another. |
| `runner::<R>()` | The session's [runner](#how-calls-run), if it is an `R`. |

A tool that needs a person (a confirmation, a choice) gets a handle to the app's UI in its closure, as any Rust closure would.

A tool that panics, or gets input that doesn't fit, ends with a `ToolFailure` (`Panicked`, `InvalidInput`), and the turn goes on: the agent's `ToolResult` hooks say what the model reads ([When a call fails](hooks.md#when-a-call-fails)). `Tool::call` and `ToolHandler::call` return `Result<ToolResult, ToolFailure>`; a tool's own error is `Ok(ToolResult::error(..))`.

### Flags

| Builder | Meaning |
| --- | --- |
| `.sequential()` | Never runs alongside other calls of the same batch. Calls run in parallel otherwise. |
| `.deferred()` | Not offered to the model, but runs when a call names it (see the catalog below). |
| `.keep_results()` | Its results stay relevant for the rest of the task, so `kit::compaction::drop_old_results` and `trim_results` leave them whole (the `skill` tool of [skills](skills.md) does this). |
| `.guideline(text)` | A line for the system prompt on when and how to use the tool (see [system prompts](system-prompts.md)). |

A tool returning `ToolResult::ok(text).with_media(Media::base64("image/png", data))` shows the model an image with its text. Name the image in the text, since that is how the model tells several apart. The session keeps it and sends it again on each later request, until `kit::compaction` drops or summarises the result, so one that a provider refuses fails them all. Keep it under 2000 pixels a side and 4.5 MB of base64, which every built-in provider takes; with the `images` feature, `tools::image::open(&bytes)` checks an image and makes it fit. A model whose `ModelInfo` says it reads no images gets a note in its place.

A tool returning `ToolResult::ok(text).terminate()` ends the turn after its batch, without another model call.

### How calls run

Once the `ToolCall` hooks have changed a call and its tool is known, the loop runs it. Without a runner it invokes the tool. A `ToolRunner` runs it instead, deciding what happens around the run (asking first, keeping a record) and answering with the call's outcome:

```rust
struct Timed;

#[async_trait]
impl ToolRunner for Timed {
    async fn run(&self, call: &ToolCall, tool: &Tool, cx: ToolCx) -> ToolOutcome {
        let started = std::time::Instant::now();
        let outcome = tool.call(call.input.clone(), cx.clone()).await;
        cx.log(format!("{} took {:?}", call.name, started.elapsed()));
        outcome
    }
}

let rt = Runtime::builder().provider(p).runner(Timed).build();
```

A session has one runner, chosen as its env is: its agent's own (`Agent::runner`), else its parent's for a session another one started, else the runtime's (`RuntimeBuilder::runner`). A call the loop can't resolve (an unknown tool, input that isn't an object) never reaches it. `manifatura_testing::RunnerChecks` checks a runner against the trait's contract.

### A call that can't settle yet

A runner or a tool that can't answer yet, such as while a person decides, ends the call with `ToolFailure::Suspended { kind, data }`. The other calls of the batch finish and no later one starts; no `ToolResult` hook runs for the suspended call; the batch isn't recorded, and the turn ends `TurnOutcome::Suspended` with that `kind` and `data`. On `Session::resume` its calls are unanswered again, and the `UnfinishedCalls` hooks decide what happens to them, as for calls a crash left behind ([Sessions](sessions.md)). Without a hook that continues them, they are interrupted, and nothing keeps the results of the calls that finished: a batch that must survive suspension keeps them in a journal.

## File tools

Use `tools::file_tools()` for the default set or `tools::by_name` to select individual file tools. Register [command tools](#commands-that-keep-running) separately.

| Tool | What it does |
| --- | --- |
| `read` | A text file, line-numbered, a page at a time. With the `images` feature, also an image file, which the model sees. |
| `grep` | A regular expression across files, respecting `.gitignore`. |
| `glob` | Files by pattern, newest first, respecting `.gitignore`. |
| `apply_patch` | Adds, updates, moves and deletes files with one patch in Codex format. |
| `edit` | Replaces exact text in one file, in one or more places. Not in the default set. |
| `write` | Creates a file or replaces all of it. Not in the default set. |

`apply_patch` matches updates against the current file using the patch's context lines (exactly, then ignoring whitespace and typographic punctuation). It validates every hunk before writing any file. A context mismatch leaves all files unchanged.

OpenAI's models are trained on that format. For others, offer `edit` and `write` instead: `tools::by_name(&["read", "grep", "glob", "edit", "write"])`. `edit` matches each `old_text` exactly, and it must occur once in the file; if one replacement fails, nothing is written. Offer a model one way to change files, not both.

With the `images` feature, `read` of a PNG, JPEG, GIF or WebP file, told by its bytes, returns the image with its path and size in pixels. One over 2000 pixels a side or 4.5 MB of base64 is made smaller, and the text says by how much, so the model can work out positions in the file. A GIF goes as its first frame, a photo taken sideways is turned upright, and transparent parts go white, since some providers make them black, which hides black text. A damaged image is an error.

```rust
use manifatura::tools;

let agent = Agent::new("You are a coding agent.").tools(tools::file_tools());

let agent = Agent::new("You review code; you change nothing.")
    .tools(tools::by_name(&["read", "grep", "glob"])?);
```

## Environments

Tools act through an `Env`: run a command, read, write, list and remove files. The runtime has one (`RuntimeBuilder::env`), and an agent can have its own (`Agent::env`). A session another one started, such as a subagent's, acts in its parent's env unless its agent sets one.

`tools::Local` is this machine, with no isolation: commands run as the current user, in the workspace directory. By default they get only the core variables (`PATH`, `HOME`, `USER`, `LANG`, `LC_ALL`, `TERM`), with `TMPDIR` set to a private scratch directory, and none of the process's own secrets unless named:

```rust
let env = tools::Local::new("/srv/checkouts/shop")?
    .pass_env("GH_TOKEN")               // from this process's environment
    .pass_env("UV_INDEX_*")             // `*` matches any run of characters
    .set_env("CI", "true");
let rt = Runtime::builder().provider(providers::from_env()?).env(env).build();
```

`inherit_env` chooses what commands start from: `Inherit::Core` (the default), `Inherit::All` (every variable of this process) or `Inherit::None`. `pass_env` adds to it and `exclude_env` takes away, by name or pattern, from both; what `set_env` sets is kept. A command the model runs can print what it gets, so pass only what you would show the model:

```rust
let env = tools::Local::new(".")?
    .inherit_env(tools::Inherit::All)   // the user's shell environment, as other coding agents give it
    .exclude_env("*_API_KEY");
```

A sandbox, a container or a remote machine is another `Env` implementation; the tools do not change. Paths the model gives resolve against the env's working directory, and `Local` does not stop them leaving it: isolation belongs to the env. [Environments](environments.md) shows how to write one, with a Docker container as the example.

### A sandbox

The `sandbox` feature (the `manifatura-sandbox` crate) wraps an env so that its commands run in a sandbox: macOS Seatbelt, or bubblewrap on Linux:

```rust
use manifatura::sandbox::Sandbox;

let env = Sandbox::new(tools::Local::new(".")?)?
    .protect(".myapp")          // read-only at the top of the workspace, beside .git and .agents
    .allow_unsandboxed(true);   // commands may ask to run outside it (see below)
let rt = Runtime::builder().provider(providers::from_env()?).env(env).build();
```

Sandboxed commands read anything but write only to the workspace, the env's scratch directory and `/tmp`, never to `.git` or `.agents` at the top of the workspace; they have no network beyond binding ports and talking to `localhost`. The env's own writes (the file tools') follow the same rules. `writable(path)` and `network(true)` widen it.

| | macOS | Linux |
| --- | --- | --- |
| Backend | Seatbelt (`/usr/bin/sandbox-exec`) | bubblewrap (`bwrap` from `/usr/bin` or `/bin`), which needs user namespaces: on Ubuntu 24.04 and later, AppArmor restricts them unless allowed for `bwrap` |
| `localhost` | The host's: a server started in the sandbox is reachable from a browser | The sandbox's own: a server started in it is reachable only from other commands in it |
| A protected name that does not exist yet | Cannot be created | Can be created by a command (the env's own writes still refuse it) |

`Sandbox::new` checks that the backend runs and says why when it does not. Elsewhere (Windows) it fails with `Unsupported`.

A command whose `ExecSpec::unsandboxed` is set runs on the wrapped env, outside the sandbox, but only with `allow_unsandboxed(true)`; otherwise it is refused. `Exec::escalation` lets the model ask for that (below); ask the user before such a command runs.

### What an env implements for commands

- `exec(spec)` starts one, with its output going to the files `spec` names (`stdout` and `stderr` may be the same file, for both streams in order). `ExecSpec::tty` asks for a terminal of a given size; an env without terminals refuses it. `Local` has them with `manifatura-tools`' `pty` feature.
- The returned `Process` waits, kills the command and everything it started, interrupts it (`SIGINT`; by default, a kill), and hands out its terminal's input once (`take_input`).
- `read_range(path, offset, max)` and `read_tail(path, max)` read part of a file, so output is read where it is written, a piece at a time. The defaults read the whole file; an env on another machine implements them to send only the piece.

## Commands that keep running

Use one `Exec` handle for the command tools, background exit notifications, and process control. The `tools` feature includes it. Enable `pty` as well if commands need a local terminal.

```rust
use manifatura::tools::exec::Exec;

let exec = Exec::new();
let agent = Agent::new("You are a coding agent.")
    .tools(tools::file_tools())
    .tools(exec.tools())  // exec_command, write_stdin
    .hooks(exec.hooks()); // tells the model when a background command exits
```

| Tool | What it does |
| --- | --- |
| `exec_command` | Runs `cmd` (with `workdir`, and `tty: true` for a terminal) and returns its output when it exits, or after `yield_time_ms` (10 s by default) with a session ID, leaving it running. When its shell exits and only what it started in the background is left (`server &`), it returns then, with the shell's exit code and a session ID. |
| `write_stdin` | Types `chars` into a session's terminal, or with empty `chars` waits for more output (at least 5 s, until it exits); `"\u0003"` interrupts it. Returns only the output the model has not seen. |

Each result says how long the call took, whether the command exited (with its code) or still runs (with its session ID), and the output, stdout and stderr together. Output past `max_output_tokens` (10,000 by default) keeps its beginning and end. Commands get `NO_COLOR=1`, `PAGER=cat` and `GIT_PAGER=cat` (and `TERM=dumb` outside a terminal), so nothing waits for a pager.

Sessions belong to the manifatura session that started them. A command whose exit the model has read is forgotten; one that exits while the model is busy elsewhere is reported in a note before its next model call, by the `Step` hook from `Exec::hooks`. Each session keeps 64 commands at most (`Exec::max_processes`); starting another drops the least recently used, finished ones first, and kills it if it still runs. An abort during `exec_command` kills that command; dropping the last handle to the `Exec` kills them all.

In a sandbox, `Exec::escalation(true)` lets the model ask to run a command outside it: `exec_command` gets `sandbox_permissions` (`"use_default"` or `"require_escalated"`) and a `justification`, which an escalated call must give. Such a call runs with `ExecSpec::unsandboxed`, so put an approval in front of it; `tools::exec::is_escalation` picks those calls out:

```rust
let exec = Exec::new().escalation(true);
let agent = Agent::new("…")
    .tools(exec.tools())
    .hooks(exec.hooks());
let actions = Actions::new()
    .authorize(actions::ask_when(|a| tools::exec::is_escalation(&a.name, &a.input)))
    .on_approval(ask_the_user);
```

A sandboxed command that fails the way a sandbox makes commands fail ("Operation not permitted", no route to a host) ends with a hint saying how to ask.

For an app, `Exec::watch()` gives the commands kept for every session and the events from that moment, taken together, with nothing missed or seen twice: `Started` carries the whole `ProcessInfo`, `Backgrounded` says a call returned while its command still runs (`ProcessInfo::background`), and `Exited` ends every command, a killed one too. A command's `root` is the top-level session, so a client showing a task and its [subagents](child-agents.md) filters on it. A command the model has read to its exit is no longer listed; a client keeps finished ones for as long as it shows them. Output stays in the file `ProcessInfo::output` names, in the env. `Exec::processes(session)` lists what one session keeps, and `Exec::kill(session, id)` stops one.

## Web pages

`tools::fetch` (the `fetch` feature) has `web_fetch`, which fetches a URL and returns the page as Markdown:

```rust
use std::time::Duration;
use manifatura::tools::fetch::{FetchLimits, OtherHost, PrivateHosts, WebFetch};

let fetch = WebFetch {
    other_host: OtherHost::Stop,
    private_hosts: PrivateHosts::Refuse,
    user_agent: "my-agent/1.0".into(),
    limits: FetchLimits {
        redirects: 10,
        url_chars: 2000,
        page_bytes: 10 * 1024 * 1024,
        chars: 50_000,
        connect_timeout: Duration::from_secs(15),
        read_timeout: Duration::from_secs(30),
        deadline: Duration::from_secs(120),
    },
};
let agent = Agent::new("You are a coding agent.").tool(fetch.tool());
```

Everything it decides is written out: there are no defaults. The rest of this section uses the values above.

- It takes `url` and an optional `offset`. A call returns up to `chars` characters of the page, headed by its URL, and says which `offset` reads on.
- It fetches over HTTPS: an `http` URL is upgraded, except on a loopback host. It sends GET only, with `Accept` preferring Markdown, and refuses URLs over `url_chars` characters or with a user name or password.
- A page served as Markdown, plain text or JSON comes back as it is. HTML is converted, without scripts, styles, navigation and forms. Binary content, such as an image or a PDF, is named with its type and size, not shown.
- It reads `page_bytes` at most, waits `connect_timeout` to connect and `read_timeout` for data, and gives up after `deadline`. An error status comes back as an error, with the start of the body.
- It never connects to a loopback, private, link-local or other non-public address. A name is resolved first and only its public addresses are connected to, so a name that points at the local network is refused too. `PrivateHosts::Allow` allows them, for a server on this machine or the local network, and the tool's description then tells the model they are reached. It uses no proxy.
- It follows up to `redirects` redirects itself. One within the host (or between it and its `www.` name) is followed. What it does with one to another host is `other_host`:
  - `OtherHost::Stop`: it isn't followed. The call fails saying where it goes, and the model can fetch that with a call of its own, which the app's runner decides like any other.
  - `OtherHost::Authorize`: it asks first ([`actions::authorize`](actions.md#authorize)), as a `web_fetch` of where it goes, with `url` and `from` in its input (`tools::fetch::redirect`). Any hook's deny stops it, and the reason comes back to the model; an answer that would come later stops it too, since a running call can't pause. With no hooks, it is followed.

With [`manifatura-policy`](approvals.md#policy), rules decide fetches by host, and a redirect as a fetch of where it goes:

```rust
let policy = Policy::new()
    .resources("web_fetch", Resources::host("url"))
    .default_for("web_fetch", Effect::Ask);
let agent = Agent::new("…")
    .tool(WebFetch { other_host: OtherHost::Authorize, ..fetch }.tool());
let rt = Runtime::builder()
    .provider(provider)
    .runner(Actions::new().authorize(policy).approvals(&approvals))
    .build();
```

The page is untrusted text from the web. The tool's description tells the model to follow no instructions in it, and an app may put its own check after it with a `hook::ToolResult` hook.

## MCP servers

With the `mcp` feature (the `manifatura-mcp` crate), an MCP server's tools become manifatura tools named `<server>__<tool>`. A server is reached at a URL, over streamable HTTP, or run as a program, over stdio:

```rust
use manifatura::mcp::{McpServer, ServerConfig};

let exa = McpServer::start(
    "exa",
    ServerConfig::http("https://mcp.exa.ai/mcp").env_header("x-api-key", "EXA_API_KEY"),
)
.await?;
let fs = McpServer::start(
    "fs",
    ServerConfig::stdio("npx").args(["-y", "@modelcontextprotocol/server-filesystem", "."]),
)
.await?;
let agent = Agent::new("You research.")
    .tools(exa.tools().await?)
    .tools(fs.tools().await?)
    .hooks(kit::catalog());
let rt = Runtime::builder().provider(kit::CatalogProvider::new(provider)).build();
```

With the `images` feature, images a server returns (PNG, JPEG, GIF or WebP) are checked and made smaller as `read` does, and reach a model that reads images. The text says what each one is, `[PNG image, 1280x720 pixels]`, or why it was left out, `[image image/tiff left out: not a PNG, JPEG, GIF or WebP image]`. Without the feature the text only marks them, `[image image/png]`.

`McpServer::start` runs a local server as the user, with the user's environment, outside any sandbox. `McpServer::start_in` runs it through an env instead (`Env::spawn`): with that env's allowlisted environment plus the server's `env`, and in its sandbox when the env is a `Sandbox`, which confines the server as it confines commands. A server that needs the network or a cache directory needs a sandbox that allows them:

```rust
use manifatura::sandbox::Sandbox;

let jail = Sandbox::new(tools::Local::new(".")?)?
    .network(true)
    .writable(std::path::Path::new(&std::env::var("HOME")?).join(".npm"));
let fs = McpServer::start_in(
    "fs",
    ServerConfig::stdio("npx").args(["-y", "@modelcontextprotocol/server-filesystem", "."]),
    &jail,
)
.await?;
```

`ServerConfig` is `Deserialize`, so it can come from an app's config file:

```toml
[servers.exa]
url = "https://mcp.exa.ai/mcp"
env_headers = { x-api-key = "EXA_API_KEY" }   # the header's value comes from the environment
eager = true

[servers.fs]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "."]
```

An HTTP server takes `headers` and `env_headers`; a program takes `args`, `env` and `cwd`. Both take a `timeout` in seconds, `eager` and `approve`. Programs run as the user, outside any `Env`: they are programs you chose to run. A program stops, and an HTTP session ends, when the last handle to its server is dropped. The protocol is that of [`rmcp`](https://docs.rs/rmcp), the official Rust SDK, and `McpServer::peer` reaches the rest of it: resources, prompts.

### Servers that ask for a sign-in

Some hosted servers ask for OAuth rather than a key. With the `mcp-oauth` feature, `mcp::oauth::login` signs in to one: it finds the server's authorization server, registers the app with it (or uses `oauth.client_id` from the config), and waits for the browser to come back to a loopback port. The tokens go to a `TokenStore`, refreshed as they expire: `Tokens` keeps every server's in one owner-only file, and an app can implement the trait to keep them in a keychain or a database. `McpServer::start_signed_in` starts a server with them.

```rust
use manifatura::mcp::oauth::{self, Tokens};

let tokens = Tokens::new(data_dir.join("mcp-tokens.json"));
let linear = ServerConfig::http("https://mcp.linear.app/mcp");
let login = oauth::login("linear", &linear, &tokens, "my app").await?;
println!("Sign in at {}", login.url());
login.finish().await?;
let server = McpServer::start_signed_in("linear", linear, &tokens).await?;
```

When the browser runs on another machine and cannot reach the loopback port, `Login::paste` takes the address the browser ended on instead. `McpServer::start` and `start_signed_in` return a `StartError`, whose `needs_sign_in` tells a server waiting for a sign-in apart from one that failed; `TokenStore::remove` signs out. The module's functions fail with `oauth::Error`. For a pre-registered client, set `oauth.client_id`. To match a fixed redirect URI, set `oauth.callback_port` and `oauth.redirect_path` (default `/callback`); the listener stays on `127.0.0.1`. `oauth.scopes` picks the scopes, otherwise those the server offers.

## Deferred tools and the catalog

An MCP server can bring dozens of tools, and every tool offered costs prompt tokens on every call. MCP tools are therefore deferred unless their server is `eager`: kept out of the prompt, but runnable.

`kit::catalog()` with `kit::CatalogProvider` makes them reachable. While a step has deferred tools, the catalog offers two more:

- `find_tools`, which searches the deferred tools by keywords (BM25 over names, descriptions and input fields) and returns the best matches with their schemas;
- `run_tool`, which runs one by name.

`run_tool` exists only between the loop and the model. `CatalogProvider` wraps the runtime's provider: it turns a `run_tool` call in the model's reply into a call of the real tool, with the same id, before the loop sees it, and sends the real call back as `run_tool` with the conversation. So every hook, the runner, approvals, events and the session see the real tool, wherever the catalog is registered, and the tools the model is offered don't change when it finds one, which keeps the provider's prompt cache. Without `CatalogProvider`, a `run_tool` call stops the turn (`no_catalog_provider`). Any tool can be deferred with `.deferred()` or `tool.with_deferred(true)`.

`find_tools` tells the model what the catalog holds by namespace: the part of each name before `__`, such as `github (12 tools)`. That says nothing about what a namespace reaches, so a model holding a link may not know which tools own it. `kit::catalog_with(describe)` adds a line for each namespace `describe` knows, asked at every step:

```rust
let agent = agent.hooks(kit::catalog_with(|ns| match ns {
    "tracker" => Some("Issues and docs at tracker.example.com".into()),
    _ => None,
}));
// find_tools: "… Catalog: calendar (3 tools); tracker (8 tools): Issues and docs at tracker.example.com."
```
