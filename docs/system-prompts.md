# System prompts

An agent's instructions are a string, and how it is built is up to the app. `kit::context` builds one the way coding agents do: a base text, guidelines from the agent's tools, the project's `AGENTS.md` files, and a few facts.

## `AGENTS.md` files

[`AGENTS.md`](https://agents.md) is a convention for instructions an agent should follow in a project: how to build it, how to run its tests, what not to touch. `ContextFiles` finds them:

```rust
use manifatura::kit::context::ContextFiles;

let files = ContextFiles::new()
    .user_file(home.join(".config/my-agent/AGENTS.md")) // the user's own, read first
    .home(&home)                                         // where the search stops outside a repository
    .load(&env)
    .await;
```

It reads, in order:

1. the user's own file, when the app names one;
2. in each directory from the repository root (the nearest ancestor with a `.git`) down to the working directory, `AGENTS.md`, or `CLAUDE.md` where there is no `AGENTS.md`.

Outside a repository the search starts at the home directory the app gives, when the working directory is under it, and otherwise looks in the working directory alone. Files are read through the env, so discovery works wherever the env points; empty files and repeats are skipped, and each file is capped at 64 KiB (`max_bytes`). `names([...])` changes the file names looked for.

### Files further down

A working directory's files are not the only ones that apply. A repository can keep an `AGENTS.md` in a subdirectory, and an agent started in a folder of repositories works in repositories whose files it never loaded. `nested` returns hooks that find those as the agent reaches them:

```rust
let hooks = ContextFiles::new()
    .home(&home)
    .nested(|call| {
        let path = call.input["path"].as_str().map(PathBuf::from);
        match call.name.as_str() {
            "read" => path.map(Touch::Read).into_iter().collect(),
            "edit" => path.map(Touch::Change).into_iter().collect(),
            _ => Vec::new(),
        }
    });
let agent = Agent::new(instructions).hooks(hooks);
```

After each successful tool call, the function names the paths it touched, each a `Touch::Read` or a `Touch::Change`; only the app knows which inputs are paths and which tools change things. From each, the directories up to one already searched are searched, stopping after a repository root and before the home directory. When the session started inside a repository, another repository's files are sent only after a change there: reading its code for reference is not the work its instructions govern. A read there sends a one-line pointer to the file instead, once, so the agent can read it before planning changes in that repository; no pointer is sent when the agent is reading that file itself. Paths are compared without `.` and `..`. Each new file reaches the model once, as a note headed with its path, so the system prompt and its cache stay as they were. The directories searched are kept in session state; a compaction forgets them, and files are sent again as they are reached.

## Building the prompt

```rust
use manifatura::kit::context::SystemPrompt;

let tools = tools::file_tools();
let instructions = SystemPrompt::new("You are a coding agent in a terminal.")
    .tools(&tools)                                   // their guidelines
    .guideline("When the task is done, say briefly what you changed.")
    .context_files(&files)
    .cwd(env.cwd())
    .date("2026-11-24")
    .build();
let agent = Agent::new(instructions).tools(tools);
```

The prompt comes out in this order:

```text
You are a coding agent in a terminal.

Guidelines:
- Read files with `read` (not cat); page through large files with offset and limit.
- …
- When the task is done, say briefly what you changed.

# Project context

Instructions from context files. Follow them; more specific (deeper) files take precedence.

## /home/me/shop/AGENTS.md

<its text>

Working directory: /home/me/shop
Current date: 2026-11-24
```

Tools carry their own guideline (`Tool::new(…).guideline("…")`), so the prompt describes exactly the tools the agent has; deferred tools add none, as the model does not see them. `section(text)` adds a block of the app's own, and with the `skills` feature `skills(&set)` the catalog of [skills](skills.md), and `fact(label, value)` another line at the end. The app passes the date, so nothing in `kit` reads the clock.

## Keeping the prompt cache warm

Providers cache the start of a prompt: a request whose system prompt and earlier messages match the previous one's is cheaper and faster. Changing the system prompt or the tools mid-session throws that away.

`kit::system_delta()` keeps the first system prompt of a session fixed. When a later step's instructions or tools differ, the model is told what changed in a note, and the cached prefix stays valid. What it declared is kept in session state, so a resumed session continues from there. Add it after every hook that changes the instructions or tools.

The same reasoning applies to anything put in the prompt: a date with the time, or a counter, changes it on every request. Tell the model in a note instead, recorded with `HookCx::note` when the value changes:

```rust
let clock = Hooks::new().on(|e: hook::Step, cx| async move {
    let today = today(); // the app's own clock
    if cx.state::<String>("app.today").as_ref() != Some(&today) {
        cx.note(format!("Today is {today}."));
        cx.set_state("app.today", &today);
    }
    e
});
```

A recorded note stays where it is in every later request, so the conversation only grows at its end. A note that a `Context` hook adds is in one request and gone from the next, which changes what came before the model's later replies. The providers can still cache the conversation before such a note (OpenAI's Responses API with [`Responses::cache_breakpoints`](models.md)), but the newest models tie their reasoning to the exact messages before it: by their APIs' docs, Claude Opus 5.6, Sonnet 5.6 and Fable 5.2 refuse a request whose earlier messages changed, and GPT-6.2 and later drop the reasoning after the change. Keep such notes for models without that check.
