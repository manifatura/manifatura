# rho

A coding agent in the terminal, built on manifatura. It lives in this repository while
manifatura grows the pieces it needs; it is not published.

```sh
cargo run -p rho                     # open the workspace; no sign-in needed
cargo run -p rho -- --continue       # the latest session here
cargo run -p rho -- --resume [ID]    # one of them, or the list
cargo run -p rho -- models           # models of every connected provider
```

Use `/connect` to connect a provider. Several can be connected at once, and `/models` lists all of their models as `<provider>/<model id>`:

- **OpenAI**: sign in with ChatGPT to use your plan, enter an API key, or use `OPENAI_API_KEY`.
- **Anthropic**: enter an API key, or use `ANTHROPIC_API_KEY`.
- **OpenRouter**: enter an API key, or use `OPENROUTER_API_KEY`.
- **OpenAI-compatible server**: see below.
- **Google Gemini (AI Studio)**: paste your AI Studio key in `/connect` or set `GEMINI_API_KEY`. Select a `google/` model, for example `rho --model google/gemini-2.5-flash`. The model list does not check key access. If you saved the key under Vertex AI, disconnect that entry and reconnect here. rho does not transfer keys between providers.
- **Google Vertex AI**: paste a Vertex express mode API key or set `GOOGLE_CLOUD_API_KEY`. For Application Default Credentials (ADC), run `gcloud auth application-default login` locally or configure `GOOGLE_APPLICATION_CREDENTIALS`. Choose ADC in `/connect` and enter `project/location` (project alone uses `global`). With no saved choice or key, rho also detects `GOOGLE_CLOUD_PROJECT` (or `GCLOUD_PROJECT`) plus `GOOGLE_CLOUD_LOCATION`. Only the target is saved for ADC. `/models` combines the built-in Gemini list with models.dev's Vertex chat models. It does not check access. You can also select an unlisted Gemini ID. Try `rho --model google-vertex/gemini-4-neon`.

The provider and the way to reach it are chosen in the command bar (← goes back a step); a key is typed in a block by the composer, and a record stays in the conversation once connected. Entered keys are masked and saved in `~/.config/rho/connections.json` (under `$XDG_CONFIG_HOME` if set), readable only by your user. Environment keys aren’t saved. A provider you haven't set up in `/connect` is connected through its key in the environment when one is set, and OpenAI through the ChatGPT plan when rho is signed in to one. Choose **Disconnect** under a provider to stop using it, even with its key in the environment; rho asks you to confirm first. `/status` shows what is connected.

`/connect` → **OpenAI-compatible server** connects to llama.cpp's `llama-server`, vLLM or a hosted API that speaks Chat Completions: enter its base URL (`http://localhost:8080/v1` to start with) and, if it takes one, a key. rho connects once the server lists its models, and saves the server with the other connections. A server with one model, as `llama-server` is, has it chosen; otherwise `/models` lists them as `server/<model id>`. rho takes the context window from llama.cpp's `/props` when the server has it.

Use `/models` to choose a model. ChatGPT lists your plan’s models; Anthropic, OpenRouter and a server list theirs, with the efforts each takes. With an OpenAI API key, `/models` and `rho models` list the IDs OpenAI returns for that key, including models for other tasks. Choose a Responses model that supports tool calls. If your key cannot list models, use `/models openai/<model-id>` or `rho --model openai/<model-id>` directly. A model ID without a provider prefix refers to OpenAI.

### Commands

| Command | What it does |
| --- | --- |
| `rho auth login` | Opens the provider and connection picker. For ChatGPT over SSH, sign in on another machine and paste the address the browser ends on |
| `rho auth logout` | Disconnects every provider, forgetting saved keys and signing out of ChatGPT. Environment keys stay set but aren't used until you connect again |
| `rho auth status` | Shows each connected provider without printing keys; exits 1 if none is connected |
| `rho mcp add <name> --url <url>` | Adds a server reached at a URL; `--header NAME=VALUE` and `--env-header NAME=VAR` (the value from the environment) for keys, `--eager` to offer its tools directly. When it asks for a sign-in, it signs in |
| `rho mcp add <name> -- <command> [args]` | Adds a program; `--env KEY=VALUE` for its environment |
| `rho mcp list` | Probes servers enabled in this workspace and reports why any others are off |
| `rho mcp get <name>` | A server's settings, availability in this workspace, and sign-in status |
| `rho mcp login <name>` / `logout <name>` | Signs in to a server that asks (OAuth), with the same paste fallback, or forgets its tokens |
| `rho mcp enable <name>` / `disable <name>` | Enables or disables a server globally; add `--workspace` to change only the current folder's setting |
| `rho mcp remove <name>` | Removes a server and its sign-in |

In `/mcp`, select a server and press `←` to turn it off or `→` to turn it on. The picker opens in **Workspace** scope, so these changes apply only to the folder you opened. To turn a server off everywhere, press `Tab` to switch to **Global**, then `←`. Tab doesn’t change any settings. A globally disabled server can’t be enabled from Workspace scope. Enabling it globally preserves any workspace overrides.

`Enter` lists tools, opens sign-in, retries a failed connection, or enables a disabled server when the active scope allows it. `Ctrl-R` reconnects an enabled server. The picker applies changes immediately in this Rho process; other running instances pick up changes the next time they start. Workspace settings are saved in your user config directory, not in the checkout.

For a pre-registered OAuth client, set the loopback port and path to match its registered URI. For example, `http://127.0.0.1:19876/mcp/oauth/callback` uses:

```toml
[mcp.slack]
url = "https://mcp.slack.com/mcp"

[mcp.slack.oauth]
client_id = "YOUR_REGISTERED_CLIENT_ID"
callback_port = 19876
redirect_path = "/mcp/oauth/callback"
```

`rho mcp add <name> --url <url> --redirect-path /mcp/oauth/callback` also sets the path. If omitted, it defaults to `/callback`.

For servers that support OAuth Client ID Metadata Documents (CIMD), set `client_metadata_url` under `[mcp.<name>.oauth]` to the HTTPS URL of your published client document. Its `client_id` must be that same URL, and its `redirect_uris` must allow rho's loopback callback. The authorization server may require the URL to be allowlisted. A pre-registered `client_id` takes precedence; without either setting, rho uses dynamic registration.

## How it works

- **Tools**: `read`, `grep`, `glob`, `apply_patch` (Codex's patch format), `exec_command` and `write_stdin`
  (commands that keep running in the background), `update_plan`, skills (`/skill:<name>`), and MCP servers. When you define subagents, rho also offers the `task` tool and a `/<name> <task>` command for each one. A command left
  in the background that exits while rho is idle wakes it to carry on.
- **Sandbox**: every command runs in it (macOS Seatbelt, Linux bubblewrap): it writes only in the workspace,
  the scratch directory and `/tmp`, never to `.git`, `.agents` or `.rho`, and has no network beyond localhost.
  rho's own writes follow the same rules.
- **Approvals**: nothing asks, except a command the model wants to run outside the sandbox (with its reason),
  typing into one that runs there, and MCP tools. Each question offers once, the session, "always" (a rule
  like `exec_command(git commit)`, saved to your rules), or deny.
- **Hooks**: programs you name under `[hooks]` in your `config.toml` run on `SessionStart`, `UserPromptSubmit`,
  `PreToolUse`, `PostToolUse` or `Stop`, in rho's sandbox, and can refuse a prompt or a call, add context, or keep a
  turn going. Each needs a `timeout`, an `output` limit and `on_failure`. A workspace can't add one. `/hooks` lists them.
- **Guards**: some calls always ask, inside the sandbox too and in auto mode, whatever your rules allow (only a `deny` comes
  first): deleting files recursively, throwing away git changes or history, running as another user, writing
  to a disk, changing permissions recursively, running downloaded code (`curl … | sh`), and MCP tools that
  delete or send. They offer no rule to remember. `/rules` lists them.
- **Auto mode**: Shift-Tab stops the questions for the session, but for the guards and your own `ask` rules;
  Shift-Tab again starts them. The footer shows `AUTO` while it is on. It is never saved; `/new`, `/sessions`
  or resuming turns it off.

- **Context**: the session keeps every tool result, but the model is sent only the current turn's and the previous
  one's; older ones become a one-line stub it can act on by calling the tool again. A long turn drops its own oldest
  results in batches past 70% of the window. Past 85%, rho asks for a handoff before the next model call,
  keeping about 20k recent tokens (at most a quarter of the history). It requests 8,192 output tokens and retries
  a cutoff once with up to 16,384 if the model allows more. A partial summary never replaces the conversation.
  Each attempt saves timing, size, usage when available and the stop reason under `rho.compaction_attempt`.
  A provider overflow also triggers compaction once per turn. If the request still overflows, the turn ends
  with your message back in the composer and the footer's context share in red.
- **Model and effort**: `/models` opens the active connection's models: ↑↓ choose one, which starts at `default`, ←→
  change the effort, Enter uses them. `default` sends no effort, so the model reasons at its own; the other levels
  are the ones the model takes. `/effort` opens the current model's efforts alone; `/effort <level>` and
  `/effort default` set one from the composer. A choice holds for this session and becomes where new ones start: rho writes it to
  `model` and `effort` in your config. A session keeps the model and effort it last ran on, whatever your defaults
  become later; `--model` and `--effort` choose for one run without saving. rho never chooses a model for you: with no
  `model` in the config, none is shown, and sending opens `/models`.
- **Rewind**: as each turn starts, rho snapshots the workspace (what `.gitignore` leaves out is left out) in a git
  repository of its own, never your `.git`. `/rewind` goes back to before one of your messages: the code, the
  conversation, or both. Restoring the files asks to confirm first. A conversation that goes back leaves the screen at that message, with the message back in
  the composer to edit. Before it changes anything, rho snapshots the files and records in the session where the
  conversation is, so the first row of `/rewind` undoes the last rewind, putting back what it changed, even one that
  stopped partway, until you send a message. That holds after a restart too: opening a session whose last rewind rho was closed in the middle
  of says so. It waits while subagents run, and while background commands run when the files go back.
- **Fork**: `/fork` picks one of your messages and starts a new session with the conversation before it, leaving the
  selected message in the composer to edit. The original session and the workspace files stay as they are. The fork
  has its own ID and title.
- **One rho per session**: a session open in another rho is not written to; rho says so and suggests `/new` or
  `/sessions`. When the screen falls behind a busy session, it reads the conversation again instead of skipping
  what it missed.

## Configuration

One file, `$XDG_CONFIG_HOME/rho/config.toml` (else `~/.config/rho/config.toml`):

```toml
model = "openai/gpt-5.2"  # new sessions start on it
effort = "medium"         # and on this effort, when the model has it
mouse = true              # wheel scrolls the transcript; false leaves the mouse to the terminal
theme = "terminal"        # default; also charcoal, dark, dracula, light or a personal theme
sidebar = false           # start with the sidebar open (Ctrl-B toggles it)
compat = ["claude"]       # also read .claude/skills and ~/.claude/skills
skill_dirs = ["~/shared/skills", "/opt/team/skills"]  # additional folders containing <name>/SKILL.md

[rules]                   # "always allow … everywhere" adds here
allow = ["exec_command(cargo test)", "mcp__exa__*"]
deny = ["exec_command(git push)"]

[rules.agents.researcher] # rules for one subagent only
deny = ["mcp__github__*"]

[mcp.exa]                 # a server: `url` (streamable HTTP) or `command` and `args` (stdio)
url = "https://mcp.exa.ai/mcp"
eager = true              # its tools offered directly, not through find_tools

[mcp.linear]              # a server that asks for OAuth: `rho mcp login linear`
url = "https://mcp.linear.app/mcp"
disabled = true           # kept, not started (`rho mcp enable linear`)
guidance = "subagents"    # its guidance only in subagents given its tools; "all" (default) or "off"
description = "Issues and docs at linear.app" # what it reaches, in find_tools' catalog; else the server's own

[mcp.fs]                  # a program runs in rho's sandbox, like rho's commands
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "."]
sandbox = "workspace"     # default; "read-only", or "off" to run it as you
network = true            # default; false keeps it to localhost
writable = ["~/.npm", "~/.cache"]  # default: where else it may write
pass_env = ["GITHUB_TOKEN"]        # your variables it may see, beyond `env`

[[hooks.PreToolUse]]      # a program run on an event; only from this file, never from a workspace
match = "exec_command(git push)"  # a rule, as under [rules]; every call when left out
command = ["~/bin/check-push"]    # gets the event as JSON on stdin, answers with JSON (Agent Plugins hooks)
timeout = "10s"           # required
output = "64KiB"          # required: what it may print
on_failure = "block"      # required: "ignore", or "block" to refuse the call
network = false           # in rho's sandbox, with the keys of [mcp.*]

[commands.env]            # which of your variables the agent's commands get, in or out of the sandbox
inherit = "all"           # default: your whole environment; "core" (PATH HOME USER LANG LC_ALL TERM) or "none"
pass = ["UV_INDEX_*"]     # more, beyond what is inherited: names or patterns
exclude = ["*_API_KEY"]   # never these, by name or pattern

```

The `rules.toml` and `mcp.toml` of earlier versions are moved into it on first start, and kept as `.bak`.

### Optional subagents

Rho ships without subagents. To add one, copy the [explorer example](docs/examples/explore.md) into `.rho/agents/explore.md` for this workspace or `$XDG_CONFIG_HOME/rho/agents/explore.md` for all workspaces (`~/.config/rho/agents` by default). On the next launch, `/explore <question>` starts it directly, and the main agent can delegate to it through `task`. A workspace file replaces the entire personal definition with the same `name`.

A subagent is an agent of its own. The Markdown body is its system prompt, after a short preamble saying it works for another agent that sees only its final reply. rho adds the guidelines of the tools it has, your `AGENTS.md` files (set `agents_md: false` to leave them out), the skills when it has the `skill` tool, and the working directory and date; the task is its first message. Frontmatter sets `name`, `description`, and optionally `tools`, `model`, `effort`, `max_steps`, `rules`, `agents_md` and `fork`; any other key is an error. Omit `model` and `effort` to inherit the session's choices.

`tools` lists the only tools the subagent has, such as `tools: [read, grep, glob, exec_command, "mcp__datadog__*"]`: the others are never offered to it, and it cannot find them with `find_tools`. Name an MCP tool `mcp__<server>__<tool>`, or all of a server's with `mcp__<server>__*`; `find_tools` and `run_tool` come with any MCP tool, and `task` only when listed. Without `tools` it has the session's tools. A name that is no tool rho has is reported at start. `tools` says what the subagent has, not what may run: the rules still decide its calls. `rules` takes `ask` and `deny` lists for that subagent only, such as `deny: ["mcp__github__*"]`; to let a subagent do more, add `allow` under `[rules.agents.<name>]` in your `config.toml`. Normal sandbox and approval rules still apply, and a prompt from a subagent names it.

Set `fork: true` to run the session's own agent instead: its prompt and tools, with the body sent before the task. A fork's requests start like the session's, so the provider can reuse its cached prompt; `tools` and `agents_md` do not apply to a fork.

What a subagent may do is the tools it has and the rules: rho has no read-only mode. To keep one from changing things, give it only tools that read (`tools: [read, grep, glob]`) and `deny` the MCP tools that write in its `rules`. An "allow for the session" answer from any subagent holds for the whole session and its other subagents.

A tool a `deny` rule refuses as a whole, with no command prefix, is never offered, to the main agent or to any subagent the rule applies to, and `find_tools` does not list it; a rule such as `exec_command(git push)` hides nothing.

### Workspace rules

A workspace can bring rules too: the project's `.rho/config.toml`, which you may share in the repository, and your own `.rho/config.local.toml`, which "always allow … in this workspace" writes. Each takes the same `[rules]` as `config.toml`. Rules from all three files are checked together, deny first: a `deny` in any of them beats an `allow` in another, and `/rules` shows every rule and where it came from.

Their `ask` and `deny` rules always apply. Their `allow` rules grant something, so the project's apply only once you trust the workspace: rho lists them at start, and `/trust` applies them. Trusting records exactly those rules; when they change, they wait for `/trust` again. `/trust off` stops. Your `.rho/config.local.toml` needs no trust unless git tracks it, since then it is the repository's too; keep it out of version control. Neither file can let a command out of the sandbox: only your `config.toml` can allow that, so a prompt to run a command outside the sandbox offers to remember it only **everywhere**.

### MCP approvals

Rules name an MCP tool `mcp__<server>__<tool>`, as `/mcp` lists them, and `mcp__<server>__*` names every tool of a server. An MCP tool asks until a rule allows it. Choose **Always allow … in this workspace** or **everywhere** at its prompt to add an `allow` rule for that tool, covering its calls with any arguments. A workspace is the folder you opened; it need not be a Git repository. Opening a nested folder separately does not use its `.rho/config.local.toml`.

A server with `approve = true` asks before every call, whatever the rules allow, and offers nothing to remember.

## Files

| Path | What |
| --- | --- |
| `~/.config/rho/config.toml` | Everything rho is configured with (below) |
| `.rho/config.toml` | Workspace `[rules]` (`allow` once you `/trust` it) and `[skills]` visibility |
| `.rho/config.local.toml` | Your own `[rules]` for this workspace; "always allow … in this workspace" writes here |
| `~/.config/rho/workspace-trust/` | The workspaces you trust, and the rules you trusted in each |
| `~/.config/rho/agents/*.md`, `.rho/agents/*.md` | Personal and workspace [subagent definitions](#optional-subagents) |
| `.agents/skills`, `~/.config/rho/skills`, `skill_dirs`, `~/.agents/skills` | Skills, one folder each with a `SKILL.md`. For duplicate names, workspace skills win, then rho's, then `skill_dirs` (later entries win), then shared user skills. Relative `skill_dirs` entries resolve from the directory containing rho's `config.toml`; `~/` resolves from your home directory. `$XDG_CONFIG_HOME` overrides `~/.config`. `/skill:<name> [request]` starts one; `/skills` lists them and sets their workspace visibility. |
| `~/.config/rho/AGENTS.md`, `AGENTS.md` | Instructions, with the workspace's from its root down |
| `~/.config/rho/system.md` | Replaces rho's own instructions when it has text; read for each new session (`/new`), and `/status` shows when it is in use. `rho prompt > ~/.config/rho/system.md` starts one from rho's own. A workspace cannot replace them: its `AGENTS.md` adds to them |
| `~/.local/share/rho/sessions/<directory>` | Sessions, one JSON-lines file each, with its title beside it in a `.label` file: rho names a session from its first message with the plan's `gpt-5.6-luna`, as Codex does, and `/sessions` lists them by title |
| `~/.local/share/rho/snapshots/<directory>.git` | The workspace as each turn found it |
| `~/.local/share/rho/mcp-tokens.json` | The tokens of MCP servers signed in to, owner-only |
| `~/.config/manifatura/chatgpt/rho.json` | The ChatGPT sign-in, owner-only |

In the chat, `/help` lists the keys and the commands: `/models` and `/effort`, `/tasks` and `/kill` for background
commands and subagents, `/rules`, `/rewind`, `/fork`, `/sessions`, `/theme`, `/sidebar` and more. Enter while the
agent works steers it before its next step; Esc stops it.

Every list opens in the command bar at the top of the screen: sessions, models, servers, skills, tasks, messages to
rewind to or fork from, `/help`, `/status` and `/rules`. Destructive actions (deleting a session, disconnecting a provider,
quitting with work still running, and restoring files in `/rewind`) open a confirmation in the command bar:
Enter or `y` does it, and Esc or `n` stops it and goes back. Actions that need you (`/connect` steps, signing in to an
MCP server, approvals) wait instead as a block by the composer and leave a one-line record when done. Typing `/` on an
empty composer opens it on the commands, and Ctrl-K,
Ctrl-R, ↓ on an empty composer and a list command such as `/models` open it on their list; Esc gives back what you
typed. Typing searches it, the matched letters underlined; ↑↓ move, ←→ change the selected row's value (an
effort, a server on or off, who sees a skill), Enter does the row's thing, Ctrl-D deletes or stops, and Esc clears
the search, then closes. Ctrl-K opens it on everything at once, grouped by kind; Tab narrows it to one kind and
Backspace on an empty search widens it again.

In `/skills`, use `←` to turn a skill off in this workspace and `→` to restore it. This personal setting saves immediately without changing the project config. An off skill stays in the picker but can’t be loaded by you or the model, including in an open session. This doesn’t remove instructions already loaded into the conversation. A skill marked **Off by project** can’t be enabled in the picker.

Press `Tab` for **Model discovery**: `←` sets **Manual only**, and `→` makes the skill **Discoverable**. These changes save to the project’s `.rho/config.toml`; use `/new` to refresh the model’s catalog. Turning a skill off and back on preserves its discovery setting, including `name-only`. `Enter` inserts `/skill:<name>` for an enabled skill without submitting it.

Use `/rename` to edit the current session's title. Enter saves it and Esc cancels.

Use `/sessions` or Ctrl-R to open this directory's sessions. Select a session and press Ctrl-D to open a confirmation
to delete the session and its subagent conversations: Enter or `y` deletes it, and Esc or `n` stops and returns to
the list. If you delete the current session, rho opens a new one.

Alt-↑ and Alt-↓ select a block of the conversation, from the latest back: Enter opens it in place (work with its
calls, a call with all its output, a subagent's whole report) or closes it, `c` copies it (a command, a patch, a report, the text)
through the terminal's clipboard, `@` puts it in the composer, and Esc lets it go.

In the composer, Alt-← and Alt-→ (or Ctrl) move a word back or on, and Cmd-← and Cmd-→ to the start or end of the
line, Cmd-↑ and Cmd-↓ of the message; Shift with any of them selects. Alt-Backspace and Alt-Delete (or Ctrl) take a
word, Cmd-Backspace the line before the cursor. Cmd reaches rho in terminals that report it, such as Ghostty, kitty and
WezTerm; others turn Cmd-← and Cmd-→ into Home and End, which work too, as do Ctrl-A and Ctrl-E.

With mouse support on, click a transcript block to expand or collapse it. To copy part of the transcript,
drag over the text and release. Use your terminal’s paste shortcut to insert it into the composer.

Paste a screenshot or drag an image into the composer to attach it, in terminals that paste the image's path. It
shows as `[Image #1]`, where Backspace takes it out whole, and goes with the message, also one sent while rho works.
An `@` before an image's path attaches it too.

Scroll over the transcript with the wheel or trackpad, or use Page Up and Page Down. The composer stays editable
while you read. Scroll back to the bottom to follow new output.

Your message keeps the composer’s `›` marker, full-width background, padding and line wrapping when you send it.
Rho’s updates and answers start with `ρ`. Wrapped lines and later paragraphs align with the first word.
Copying the text leaves the markers behind. Extra space separates tool activity from the next reply.

What rho does between two messages is one grey row: `Read 6 files · searched 4 times · ran 2 commands · memento
context, read ×4`. A call on its own is named: `Read docs/hooks.md`. Click the row, or select it with Alt-↑↓ and press
Enter, for the calls in the order made, with rho's thoughts among them; each of those opens to its result. A result
that is a JSON object shows a field a line. Thoughts with no call beside them don't show.

What you would want to see without asking has rows of its own:

- **Failures**, with a red `✗` and the last lines of output. Reading a file that isn't there is not one: the row counts
  it, `1 not found`.
- **Edits**, with their diffs: up to 20 rows for a call, and Enter for the rest. The words that changed within a line
  stand out. With at least 156 columns inside the block, updates show old and new code side by side; narrower ones, and
  new and deleted files, use the full width. Older sessions show the context saved in the patch without line numbers.
- **Commands that changed files**, with the same diffs. rho compares a snapshot from before the call with one from after
  it, so it can't tell the command's changes from yours in that moment, and it doesn't see what a background command
  changes while rho isn't waiting on it. Files `.gitignore` leaves out don't show, the first 20 of many do, and where a
  snapshot takes over a second rho stops taking them for commands.
- **Plans** and **subagents**.
- **What is running**, under a dot: how long it has, the command, and what is known of its output, or a subagent's
  latest calls. A call over within a second never shows. A background command keeps its row until it exits, then joins
  the work around it if it went well.

The row above the composer says what rho is doing, for how long, and how many tokens it wrote in the turn's finished
model calls; Esc stops it.

All of it takes its colours from the theme. Use `/theme charcoal` for syntax-colored code with muted red and green
change bands, or `/theme terminal` to keep your terminal's sixteen colors, where the changed words are bold.

A turn keeps one plan block, brought up to date as the plan moves on; when
the turn finishes, a step still in progress is ticked. Secondary text is grey, never the terminal's faint mode. There is no header: the sandbox and the session are in
`/status`, and rho only says at the start when it runs without a sandbox. The footer shows the model in bright, then
effort, a context meter that turns yellow at 80% and red at 95%, what the session has spent and the folder, and on the
right the keys that matter now. A dim line under each turn gives its model, how long it took, how fast the model wrote
and what it cost (`anthropic/claude-opus-5-5 · 12s · 45.2 tok/s · $0.031`), and a finished call shows how long it ran.

What a call costs is what its provider reports (OpenRouter), or else its price in [models.dev](https://models.dev)'s
catalog, which rho fetches at each start into `~/.cache/rho` and reads from there when offline. Each call's cost is saved
in its session. rho checks date-based rates against the UTC date of the call. Unknown costs show as `$?` or a `+`
after a partial total. ChatGPT-plan and server calls cost nothing.

The footer shows tokens used and the context limit. `/status` shows exact counts and how many calls reused cached
input, including subagents. A call that only writes to the cache does not count as a hit.
An approval is a block that waits for you, each answer led by its letter.

`/models` lists the models under a heading for each connected provider, a row each with its id and efforts, `default`
first, and the session's model marked `●`. Names show whole; on a terminal too narrow for one, the selected model's full
name shows under the list. Typing searches every provider, by model or provider name. ↑↓ move to a model at `default`,
Tab and Shift-Tab to the next or previous provider, ←→ change the effort, Enter uses them here and for new sessions.

Ctrl-B (or `/sidebar`) toggles the full-height sidebar. At 100 columns or wider, it sits beside the transcript and composer.
On narrower terminals, it overlays their right edge without rewrapping the transcript. Scroll the sidebar with
Shift-PgUp/PgDn or, with mouse support on, the wheel over the pane. PgUp/PgDn still scroll the transcript.
The sidebar shows the session’s model, effort and context, every background command, subagent,
MCP server and skill. Set `sidebar = true` to start with it open.

`/theme <name>` recolours the entire transcript and saves the choice. The `answer` colour sets the base
background, including the space between messages.

`terminal` uses your terminal's own colours and is the default. The other presets ship as [standalone TOML files](themes/).
To compare the four bundled palettes on one sample conversation, run
`cargo test -p rho preview_bundled_themes -- --ignored --nocapture`. It prints the path to a local HTML preview.

To make a personal theme, copy [dracula.toml](themes/dracula.toml) to `$XDG_CONFIG_HOME/rho/themes/mine.toml`
(or `~/.config/rho/themes/mine.toml`), edit its colours, restart rho, and run `/theme mine`. Each file defines the
whole theme, including syntax colours. Use a distinct filename; rho reports invalid or duplicate themes at startup.

While subagents run, the agents strip over the composer lists them under `main`, newest first, each with what it is
doing now; one that finishes leaves the strip (unless it is the one shown) and stays in the task list. ← → on an empty
composer step through main and the running subagents: the screen switches to the one chosen, its conversation drawn again and
followed live, with `‹ main` and the subagent in the footer. On a terminal 160 columns or wider the session stays on
the left and the subagent shows beside it. ↓ selects in the strip (↑↓, Enter shows the selected one).
While a subagent is shown, what you type is sent to it before its next step; a finished one only reads. Esc, ← back to
main, or Enter on its row in the strip goes back to the session, and any command does too.

The background tasks are the commands left running and the subagents started. `/tasks` (or `t` in the strip, ↓ when
there are no subagents, or a click on "N in background" with `mouse = true`) lists them: Enter on a command shows its
output as it runs, Ctrl-D stops it, and Enter on a subagent shows it as ← → would. Past five finished tasks, the rest wait
behind an "earlier" row.
