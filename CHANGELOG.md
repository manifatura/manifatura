# Changelog

All notable changes are recorded here. The project follows [Semantic Versioning](https://semver.org); before 1.0, a minor version may change the API.

Each release lists its changes by crate, with breaking changes first under **Breaking**. New entries start from [`.github/release-notes.md`](.github/release-notes.md).


## Unreleased

### manifatura

- New features: `durable`, `flow`, `providers-vertex`, `providers-gemini`, and `auth-google` (off by default).
- New feature `actions` (default), `manifatura::actions`; `policy` and `durable` enable it, and `policy` no longer enables `kit`.
- Added `examples/actions.rs`, the whole composition: `Actions` with a durable journal, durable gates and policy.

### manifatura-actions

- New: what an agent does, who may allow it, and what it did. `Authorize`, the hook event asking whether an `Action` may happen (`Authorization::Allow`, `Deny` or `Suspend`; every hook must allow), and `authorize(&cx, action)` for what a tool finds while it runs.
- `Actions`, a `ToolRunner` that replays a call from its `Journal`, asks the `Authorize` hooks about it as it will run, marks it started, runs it and records it, always in that order. `Actions::new(journal)` takes its journal, such as `MemoryJournal` for the process; it suspends a call rather than run it unrecorded.
- `required()`, the hooks every bundle relying on `Actions` brings: a turn whose runner isn't `Actions` stops (`no_actions_runner`), and a batch `Actions` suspended in this process continues when the session resumes.
- `ask`, `ask_when`, `ask_by` and `Approvals::ask_by`, `Authorize` hooks that ask someone, formerly `kit::approve`, `approve_when`, `approve_by` and `Approvals::approve_by`; `scope` and `when` functions take an `Action`.
- Moved from `manifatura-kit`: `Action`, `Answer`, `ApprovalEvent`, `Approvals`, `Request`, `approval_key`, `call_scope`, `record`, `tool_alias`, `tool_matches` and `name_matches`.
- An abort while the journal looks a call up ends it as `ToolFailure::Interrupted`.
- An abort while the `Authorize` hooks wait ends the call as `ToolFailure::Interrupted`, not as a denial: `ask`, `ask_when`, `ask_by` and `Approvals` no longer answer for the person. `Approvals::ask` takes no `Abort`; a request whose asker goes away is cancelled. Breaking.
- `Authorize::tool`, the tool a call runs, for hooks that name tools their own way; `Actions::journal_as`, its journal by type.

### manifatura-auth

- `google::ApplicationDefault`, behind the `google` feature (off by default): discovers and refreshes Google Application Default Credentials for Vertex AI projects.
- `openai::SignIn` and `openai::Login` `Debug` output redacts bearer tokens and OAuth secrets.

### manifatura-core

#### Breaking

- `ModelCall` keeps the call's `stop: StopReason`, so a session and `Event::MessageAppended` say whether a reply finished, was cut off at the output limit, aborted or failed. `ModelCall` is no longer `Eq`. Session files recorded before it have no `stop` on their model calls and don't load.
- Added `EffortChoice { Default, Set(Effort) }`, a session's choice of effort, in place of `Option<Option<Effort>>`: `Session::set_reasoning` takes it, and `SessionStatus::session_reasoning` and `Record::ModelChange::reasoning` are `Option<EffortChoice>`. Stored as before (`null` and the level's name), so sessions read as they did.
- Replaced `Content::Image { media_type, data }` with `Content::Media { media_type, source: MediaSource }` (`MediaSource::Base64` | `MediaSource::Url`), with convenience constructors `Content::image`, `Content::image_url`, `Content::media`, and `Content::media_url`.
- `Turn::wait()` now returns `Result<TurnOutcome, Error>` (`TurnOutcome::Replied(Reply)` | `TurnOutcome::Suspended(Suspended)`) instead of `Result<Reply, Error>`, and `Event::TurnCompleted.result` now carries `Result<TurnStatus, Error>` (`TurnStatus::Completed` | `TurnStatus::Suspended { kind, data }`).
- `hook::ToolResult` is now `#[non_exhaustive]` and exposes read-only `state_writes` and `custom` records written by the tool (`hook::ToolResult::new` constructs one in tests).
- `Session::child`, `HookCx::child`, and `ToolCx::child` now require an explicit `SessionId` (matching `Runtime::session`), dropping core's auto-generated child id format so callers control deterministic or fresh (`SessionId::new()`) ids uniformly.
- A session another one started (`Session::child`, `HookCx::child`, `ToolCx::child`, `Session::fork`) acts in its parent's env when its agent sets none, instead of the runtime's.
- Removed `Agent::hooks_first`.
- `hook::ToolCall` is a transform: a hook returns the call as it should run. Removed `ToolDecision` and the event's `tool` field; whether a call may run is the runner's to decide, such as `manifatura-actions`' `Actions`.
- Removed `hook::Authorize`, `hook::Authorization`, `ToolCx::authorize` and `HookCx::authorize`; `manifatura-actions` has `Authorize` and `authorize`.

#### Changes

- Added `ToolRunner`, the strategy that runs a resolved tool call, set with `RuntimeBuilder::runner` or `Agent::runner` and inherited by child sessions like the env; `ToolCx::runner` and `HookCx::runner` find it by type.
- Added `ToolFailure::Suspended { kind, data }`: a call that can't settle yet lets its batch's running calls finish, starts no later one, and ends the turn `Suspended` without recording the batch.
- Added `ToolCx::message_entry`, the entry of the assistant message a call came from.
- Added `ToolCx::state_writes` and `ToolCx::custom_records`, what a call has written so far.
- Added `ToolCx::tools`, the tools of the step the call came from, as the `Step` hooks left them.
- `ToolFailure` deserializes, for a journal that keeps a call's outcome.
- Added `Session::fork(message_id, id)` to start an independent session with a caller-supplied ID and the history before the selected user message. The original session stays unchanged.
- Added `OutputFormat` (`JsonObject`, `JsonSchema { name, schema, strict }`), `ModelRequest::output`, and `ModelInfo::structured_output`.
- Added `Session::resume()`, `hook::UnfinishedCalls` (`UnfinishedDecision::Interrupt` default, `UnfinishedDecision::Continue(tools)`), `ToolDecision::Suspend`, and `HookCx::suspend` for re-entrant, process-surviving turns without adding durability opinions to core.
- Added zero-I/O boundary getters on `HookCx` (`leaf`, `last_message_entry`, `last_branch`, `entry_count`) and read-only `Session::inspect()` (`SessionSnapshot`).
- Added `CompactCx::custom`: a compactor records data outside the conversation, kept and emitted as `Custom` events even when it returns an error.
- `Session::set_state` and `Session::append_custom` return `Err(Error::Store(_))` instead of silently writing `null` when serialization fails; `HookCx` and `ToolCx` `set_state` and `custom` panic on unserializable values (caught by the hook/tool panic boundary) instead of erasing existing state.

### manifatura-durable

- `Durable::new(storage, code, on_resume)`: `on_resume` decides each call a resuming batch finds started without an outcome, as `on_crash` did, and, when `code` (the app's identity for the code running now, kept with each call) is given, each call that finished under another. It is async, gets a `Resuming` (the call and its `CallKey`, whether it finished, the code that recorded it, how many times it started across processes) and answers a `Resume`: `Replay`, `RunAgain`, `Deny`, `Suspend`, or `Answer(Recorded)`, what the app found out, such as by asking the system the call wrote to, kept as the call's outcome and replayed from then on. `CallEntry` keeps `code` and `starts`, and `Storage::record_call` takes the `CallEntry`. Replaced `CrashRecovery` and `on_crash`. Breaking.
- `docs/durable.md` says which hooks run again when a session resumes (`which_hooks_run_again_on_resume` checks it) and which test backs each resume promise.
- Reworked onto `manifatura-actions`, before its first release: `Durable` is a `Journal` for the `Actions` runner, keeping calls in `Storage` (`MemoryStorage`, `FileStorage`, formerly `Journal`, `MemoryJournal`, `FileJournal`). `Durable::hooks` continues unanswered calls and checks the runner; `Durable::gates` makes `Gate`s and `DurableApprovals::gate_by` into `Authorize` hooks. A session keeps one batch, cleared when the next starts or by `Storage::clear_session`; each call is kept with its tool and input, and a different call under its id suspends (`changed_call`). Files carry a version. `Durable::new(storage, on_crash)` takes the app's decision for a call a crash left started, with no default. Removed `Durable::with`, `Durable::idempotent_tools`, `Durable::on_crash`, `Durable::wrap`, `Durable::gate`, `Storage::clear_batch` and `BatchKey::last_branch`; `testing::JournalChecks` is now `testing::StorageChecks`.
- New, as `manifatura::durable` behind the `durable` feature (off by default): `Journal` trait (`MemoryJournal`, atomic fsync-backed `FileJournal`), `Durable` hooks bundle (`hooks()` and `wrap(inner)` for composing with `manifatura-policy`/`kit::Approvals`) with `CrashRecovery` / `idempotent_tools` / `Gate`, `DurableApprovals` for process-surviving human approvals, and `testing::JournalChecks` conformance suite (feature `testing`).

### manifatura-flow

- New, as `manifatura::flow` behind the `flow` feature (off by default): typed `Graph<S>` state machine, `FlowRunner` (`run`/`resume`, optional `max_transitions`), `node`, `agent_node` (deterministic child session reattachment + `manifatura-durable` suspension bubbling), `model_node` (single-shot structured routing, as a child turn hooks see), `wait_node`, `parallel` fan-out/fan-in (every branch's result reaches the join), and free `Session::branch` step-level rewind. A session holds several runs, a step stores only the fields it changed, and dropping a run aborts its child turn. `agent_node` makes its agent from the state, `Prompt::after` gives it earlier messages, and `FlowRunner::on_child` lets the app follow a node's session.

### manifatura-kit

#### Breaking

- Removed `approve`, `approve_when`, `approve_by`, `Approvals`, `Action`, `Answer`, `ApprovalEvent`, `Request`, `approval_key`, `call_scope`, `record`, `tool_alias`, `tool_matches` and `name_matches`: they are in `manifatura-actions`, with `approve*` renamed `ask*`.

- `run_tool` moves out of the hook chain into `CatalogProvider`, which wraps the runtime's provider: it turns the model's `run_tool` calls into calls of the real tool before the loop sees them and sends them back as `run_tool`. Every hook sees the real tool wherever `catalog` is registered, and the tools offered stay the same, so the prompt cache holds. `catalog` no longer has a `ToolCall` hook; without `CatalogProvider` a `run_tool` call stops the turn (`no_catalog_provider`). Removed `unwrap_call`. Breaking.
- `catalog` lists and searches the deferred tools a step has after every `Step` hook, so a tool another hook leaves out, such as one `Policy::hide_denied` hides, is neither listed nor found in either registration order.
- `repair` is a transform: it returns the call with its input repaired.
- A `Summarizer` summary that reaches `max_tokens` fails the compaction instead of standing in cut off, and a failed summary says why: the limit reached before any text (and whether reasoning spent it), the summary cut off, or the model stopping without one.

#### Changes

- Added `continue_cut_off(message)`: keeps a turn going, with `message` as a continuation, when the model's reply was cut off at the output limit with no tool calls.
- Added `generate` (`generate_text`, `generate_json`, `generate_object<T>`, `Generated<T>`, `GenerateError`) for single-shot, non-loop structured generation on any `Provider`.
- Added `command`: programs as hooks, in the Agent Plugins portable hooks contract (§7.3). `CommandHook::new(event, argv, limits, on_failure)` on `SessionStart`, `UserPromptSubmit`, `PreToolUse`, `PostToolUse` or `Stop`; `CommandHooks::new(commands, env, profile)` and `hooks()`. Limits and failure handling are required; programs run through an env; `CommandHook::digest` for keeping trust.
- `compaction::auto` compacts before the next model call, not after a finished answer: it checks the context in a `Step` hook, so a session left over its threshold compacts when the next request comes, even after it is reopened.
- `compaction::drop_old_results` and `DropResults` also leave large successful tool results out of what is summarised. Calls, short results, errors, and results of tools that keep theirs or that the agent's tool list doesn't have stay.
- `compaction::Summarizer`: added `retry_max_tokens`, one more try with a larger budget for a summary cut off at its limit, and `record_attempts(kind)`, a custom record of each attempt's size, duration, usage and outcome, without the transcript or the reply. Both are off by default. It reads the limits of the model that writes the summary, not the session's.
- `compaction::SUMMARY_PROMPT` asks for a handoff to continue from: the current goal, decisions, finished work, open problems and next actions.
- `compaction::transcript` keeps the start and the end of a transcript that is still too long, instead of only the start.
- `task::budget` records its step notes in the child's session instead of adding each to one request. A note gone from the next request changed the history before the model's reasoning, which Claude Opus 5.6, Sonnet 5.6 and Fable 5.2 refuse by Anthropic's docs, so on them the request for a child's report would fail.

### manifatura-mcp

- `McpServer::tools` times out after `ServerConfig::timeout` (or 30 s when unset) instead of waiting indefinitely on a stalled server.

### manifatura-policy

- `Action` and the approvals it asks through come from `manifatura-actions`; it no longer depends on `manifatura-kit`.
- `Policy::hooks(&approvals)` replaces `Policy::tool_calls` and `Policy::authorize`: one `actions::Authorize` hook for every call and every action a tool asks about, with `actions::required`. Breaking.
- `Resources::shell` no longer auto-allows commands that redirect output to a file (`>`, `>>`, `&>`, `>|`), while still allowing fd duplication (`2>&1`) and `/dev/null` redirections.
- Glob matching runs in polynomial time instead of backtracking exponentially on repeated wildcards.

### manifatura-providers

- `responses::Responses` sends one cache key per conversation, derived from the model, the system prompt and the first message: as `prompt_cache_key`, and as the `session_id` and `conversation_id` headers a ChatGPT sign-in routes its prompt cache by. Before, that route gave every call a cache of its own, and almost nothing was reused.
- Added native `OutputFormat` serialization across OpenAI Chat (`response_format` + `Compat::structured_outputs`), OpenAI Responses (`text.format`), Anthropic (`output_config.format`), and Gemini/Vertex (`generationConfig.responseMimeType` + `responseJsonSchema`), returning `ErrorKind::InvalidRequest` when unsupported; added `ModelOverride::structured_output`.
- Mapped `Content::Media` (`MediaSource::Base64` and `MediaSource::Url`) for images, PDFs, and audio across all four adapters, returning `ErrorKind::InvalidRequest` for unsupported MIME types instead of silently dropping them.
- `Gemini`, behind the `gemini` feature (off by default): streams Gemini models from the Gemini Developer API (AI Studio) with `Gemini::key`, and registers as `google` in `from_env()` when `GEMINI_API_KEY` is set.
- `Vertex`, behind the `vertex` feature (off by default): streams Gemini models on Google Vertex AI with a Cloud API key (`Vertex::key`) or refreshable project credentials (`Vertex::project`), signed tool-call replay, thinking levels, and context-limit classification.
- A strict `OutputFormat::JsonSchema` works on OpenAI and Anthropic with a schema from `schema_for`, and so do `kit::generate_object` and other typed output. OpenAI refused every such schema for not setting `additionalProperties: false`. The providers now close each object and send `oneOf` as `anyOf`. The OpenAI ones require each property that may be `null`, and send a schema strict mode can't express, such as a map or a field that may be left out but not `null`, as it is, without `strict`. The Anthropic one moves limits its API refuses, such as the `minimum` of an unsigned integer, into the description, and fails with `ErrorKind::InvalidRequest`, naming the field, for a map, a tuple or a value of any type.
- Dropping a provider's stream ends its request at once. Before, the request went on until the server sent something more, so a model could keep writing a reply nobody read. An abort also ends a call whose error response stalls. A token refresh under way is still finished.
- SSE event buffering is capped at 16 MiB so an unterminated or oversized event fails the stream instead of growing without bound.
- `Responses` sends the system prompt as a `developer` message at the start of the input instead of as `instructions`. GPT-6.2 and later put `instructions` after the conversation and never cache them, so the whole system prompt was paid for in full on every request.
- System notes at the end of a request no longer keep the conversation from being cached. `Anthropic`, and `Compat` with `cache`, put their mark before the notes rather than on them. `Responses::cache_breakpoints(CacheMarkers)` (none by default) does the same for the models it names: GPT-5.6 and later take the mark, and earlier ones refuse it. `CacheMarkers` is also at the crate's root.
- An Anthropic reply that stops with `schema_enforcement_failed` ends with `StopReason::Error`, kind `Other`. Before, it counted as a finished reply, so output the API says to discard could be used.

### manifatura-sandbox

#### Breaking

- `Sandbox::read_only` is removed: use `Sandbox::workspace_writable(false)` instead, which works on both macOS and Linux while keeping `writable` and `network` settings.

#### Changes

- `Sandbox::exec` validates `stdout` and `stderr` paths against writable roots and protected directories for all sandboxed commands.

### manifatura-skills

- `SkillSet::hooks` decides from the skill tool's result instead of answering the call: the tool always returns the instructions and keeps no state, and the hooks replace a repeat with the note.

### manifatura-testing

- Added `RunnerChecks`, which checks a `ToolRunner` against the trait's contract.
- Added `JournalChecks`, behind the `actions` feature, which checks a `manifatura_actions::Journal` against the trait's contract.

### manifatura-tools

- `WebFetch` is a struct the app writes out in full, with no defaults: `other_host` (what to do with a redirect to another host: `OtherHost::Stop` leaves it to the model, `OtherHost::Authorize` asks with `manifatura_actions::authorize`, as a `web_fetch` of where it goes, `fetch::redirect`, so the rules for that host decide it), `private_hosts` (`PrivateHosts::Refuse` or `Allow`), `user_agent`, and `limits` (`FetchLimits`: redirects, URL length, page bytes, characters a call, connect and read timeouts, a call's deadline). `WebFetch::tool()` builds the tool. Removed `WebFetch::new`, `user_agent`, `private_hosts`, `web_fetch`, `fetch::Redirect`, `WebFetch`'s `Default`, and the `MAX_BODY`, `MAX_CHARS`, `MAX_URL` and `MAX_REDIRECTS` constants. Breaking. The `fetch` feature depends on `manifatura-actions`.

## 0.12.0

### manifatura-core

#### Breaking

- `Event::MessageAppended`, `Custom` and `Compacted` carry `entry`, the entry they recorded, and `Custom` carries the `call_id` of the tool that wrote it. Code that builds these variants, or matches them without `..`, needs the new fields.
- A prompt's turn sends `InputPlaced` after `TurnStarted`, and a note or custom record written between turns sends `MessageAppended` or `Custom`. Code that expects an exact sequence of events sees the new ones.
- `TtySize` has no `Default` (24 × 80) in core: `TtySize::new(rows, cols)` gives a size, and `manifatura-tools` starts its terminals at `exec::DEFAULT_TTY`.
- `ModelInfo::context_window` and `max_output` are `Option<u32>`: `None` when nobody said. `ModelInfo::new(id)` takes the id alone; `.context_window(n)` and `.max_output(n)` set what is known.
- The test helpers left core for their own crate, `manifatura-testing`, and core's `testing` feature is gone. `manifatura::testing`, with the umbrella's `testing` feature, works as before; a crate that used `manifatura-core`'s feature depends on `manifatura-testing` instead.
- `ProviderError` is `#[non_exhaustive]`, built with `ProviderError::new(kind, message)`, and carries `retry_after`, the wait the provider asked for before another try.
- `Session::follow_up` and `HookCx::follow_up` are removed. A message for after the current work is a `prompt`, which queues the next turn; a hook that keeps the turn going returns `Next::Continue`.
- `hook::Next::FollowUp` is renamed `Next::Continue`.
- `Session::steer` returns `Option<Steered>`, naming the steer's id and the turn that took it, in place of `bool`.
- `Agent::max_steps` is removed, and core has no step limit: a turn runs until the model finishes, a hook stops it, or it is aborted. `kit::max_steps(n)` is the limit as a hook, counting model calls since the last prompt or steer.
- `Error::Failed(String)` is split by cause: `Error::Stopped(Stopped { kind, data })` for a hook that ended the turn, `Error::Panicked(Panicked { hook, message })`, `Error::Compaction(CompactionError)`, `Error::NoModel` and `Error::NoEntry(id)`. `Error::Closed` carries what panicked when a panic outside a turn closed the session. `Error` is `Clone`, `PartialEq` and `Serialize`.
- `HookCx::fail(reason)` is now `HookCx::stop(kind, data)`: the turn ends as `Error::Stopped`, with the hook's own kind and data. The first stop of a turn wins.
- `Outcome` is removed: `Event::TurnCompleted` carries `result: Result<(), Error>`, the same error `Turn::wait` gives.
- `Event::ActionResult` carries `outcome`, what the tool did (a `ToolOutcome`), and `sent`, the `ToolResult` the model got, in place of `output` and `is_error`. `ToolResult` and `ToolFailure` are `Serialize`.
- `Compactor::summarize` returns `Result<String, CompactionError>`; a compactor's own failure is `CompactionError::Compactor(message)`.
- `Compactor::keep_recent_tokens` has no default and takes the context's size in tokens: `keep_recent_tokens(&self, context: u64)`. Core no longer caps what is kept at a quarter of the context; `kit::Summarizer` does, as before.
- `hook::Input` is `#[non_exhaustive]` and carries `kind`, an `InputKind`: `Prompt`, `Steer`, `HookSteer` or `Continuation`. Build one with `Input::new`.
- `StoreError` is `PartialEq` and `Serialize`, as its message and whether it is a conflict.
- Core no longer estimates tokens by itself. Context use (`context_tokens` in events, hooks and `SessionStatus`, and compaction's token counts and cut) is what the provider last reported, plus the count of an `Estimator` the agent supplies with `Agent::estimator`; without one, nothing is added. `estimate_tokens` is gone; `kit::tokens::Chars` is the 3.5-characters-a-token estimate it made.
- Core writes nothing the model reads. A call that ends without its tool's own result is a `ToolFailure` (`Unknown`, `InvalidInput`, `Denied`, `Panicked`, `Output`, `Interrupted`): `hook::ToolResult.result` is a `ToolOutcome`, `Result<ToolResult, ToolFailure>`, and the agent's `ToolResult` hooks decide what the model reads. A failure no hook answers is an error result with no text. Gone: "unknown tool …", "the arguments were not a JSON object …", "denied: …", "the tool panicked", "invalid input: …", "could not serialise tool output", and "ok" for a tool that returns `()`, which is now empty.
- `Tool::call`, `ToolHandler::call` and `IntoToolResult::into_tool_result` return `ToolOutcome`. Tools built with `run`, `run_json` and `run_text` don't change.
- Tool calls a stopped process left without results are no longer given one each time the session is read. The next turn first gives each `ToolFailure::Interrupted` through the `ToolResult` hooks and records the results.
- A compaction's summary goes in front of the model as the compactor wrote it, with no prefix; `Record::Compaction.summary` is that message.
- The fixed cap of 8 retries of a model call is gone. A retried call goes through the `Step` hooks again, so `kit::max_steps` bounds a hook that always retries.
- A reply cut off at the output token limit in the middle of a tool call is a failed model call, `ErrorKind::OutputLimit`, which reaches `ModelError` hooks; with none, the turn fails. Before, its calls were answered with a fixed message asking the model to retry with a smaller call. Nothing of the reply is recorded, so a retry, perhaps with a higher `max_tokens`, sends the same request.
- `Input` hooks run on every user message, steers and continuations included, not only on prompts. A dropped steer is left out and the turn goes on; a dropped continuation ends the turn unless a steer is waiting.
- The `Env` contract says that dropping a `Process` stops the command and everything it started, as `kill` does, and how links behave: `list` reports one as `FileKind::Symlink`, `stat` and `read` follow it, and `remove` takes the link. An `Env` outside this repository may need to change; `manifatura-testing`'s `EnvChecks` finds out.

#### Added

- `IntoToolResult` for `Result<T, ToolFailure>`: a tool that wraps another returns the `ToolOutcome` it got, and the other's failures pass on as they are.
- `Session::watch`: what the session has that isn't recorded yet (`InFlight`: the leaf, status, the running turn's streamed text and open tool batch, queued input, why it closed), and its events from that moment, taken together, so a client misses and repeats nothing.
- Events for every change a client shows: `InputQueued`, `InputPlaced` and `InputDropped` for prompts and steers, `MessageDropped` when a failed call's streamed text won't be recorded, `StatusChanged`, `BranchChanged` and `SessionClosed`.
- `Event::entry`, the entry an event names. `SessionStatus` is `Serialize`.
- `Response::failed(error)`: a failed call with its `ProviderError` as it is.
- `ErrorKind::OutputLimit`.
- What a failed model call used is recorded as a `ModelCall`, as an aborted call's already was, so it counts toward the session's spend.
- `Session::steer_turn(turn, text)`: steers only the turn it names, so a client that steers what it saw running can't reach a later turn.
- `Agent::abort_grace(wait)`: how long an aborted turn waits for its running tool calls. A call still running then is dropped and ends with `ToolFailure::Interrupted`, so a tool that ignores its abort doesn't hold the turn. Unset, the turn waits for every call, as before.
- `ToolFailure` and `ToolOutcome`.

#### Fixed

- `Session::status` was empty until the session's first job ran, so a client saw no model on the first events of a turn, such as `InputQueued`. It is known from the moment the session is read, as its first prompt or query does.
- A turn a hook ended and then aborted, to stop a running call, ended as aborted and lost why. It now ends as `Error::Stopped`.
- A hook that panicked outside a turn (`SessionStart`, or while compacting) stopped the session's worker, and every call after failed with `Error::Closed`, saying nothing of why. The session now closes with `Error::Closed(Some(panicked))`, naming the hook and its message, for every call after.
- A hook that panicked in a turn failed it with "internal error: the turn panicked". It now fails with `Error::Panicked`, naming the hook.

### manifatura-testing

New: the test helpers, moved out of `manifatura-core`.

#### Added

- `MemoryEnv::yielding()`: every file operation yields to the runtime first, so calls made together interleave as on a real filesystem, and a race between them shows in a test.
- `StoreChecks`: checks a `Store` against everything its docs promise, on new storage for each check, opened as often as the check asks to stand for other processes and restarts. `deletes` and `shared` say what the store offers. The `Store` docs now say a store takes every path-safe id and may refuse others.
- `EnvChecks`: checks an `Env` against everything its docs promise, each check on a fresh env (`Fresh`), and reports each failure by name (`Report`). `without_commands`, `without_tty`, `without_spawn` and `without_symlinks` say what the env doesn't offer.
- `MemoryEnv`: an env whose files are in memory, for tests of tools, hooks and apps. It runs no commands, and `fail(EnvOp, path, kind)` makes one operation on one path fail.
- `ScriptedProvider` can fail on purpose: `breaks_after(text, error)` streams text and then breaks, `ends_after(text)` ends without a final response, and `hangs()` never answers until the call is aborted.
- `FailingStore` wraps a store and fails when told to: the next append of a batch, after keeping part of it (`fail_next_append`), or every append and load of one session (`break_session`) or of the sessions whose ids pass a test (`break_where`), such as a child's.
- `tools`: `panics`, `ignores_abort` and `waits_for_abort`, tools that misbehave on purpose.

#### Fixed

- A `ScriptedProvider` step that panicked poisoned the script, so every later call panicked too, from any session. Only its own call fails now, and its request is recorded.

### manifatura-providers

#### Breaking

- `Anthropic` marks no cache breakpoints unless `cache(true)` is set (`cache = true` in `ProviderConfig`). Without them Anthropic's API caches nothing.
- The Responses API asks for no reasoning summary unless `Responses::reasoning_summary` is set, and no longer sends `parallel_tool_calls`; the API's default applies.
- The providers set no HTTP timeouts of their own: 15 s to connect and 180 s between reads are gone. `connect_timeout` and `read_timeout` on `OpenAi`, `Responses` and `Anthropic` (`connect_timeout_ms` and `read_timeout_ms` in `ProviderConfig`) set them; unset, a stalled call waits until it is aborted.
- The providers invent no model limits. A listed model whose server doesn't give its window or output limit has `None`, not a 200,000-token window and a quarter of it for output; `openai::DEFAULT_CONTEXT_WINDOW` and `DEFAULT_MAX_OUTPUT` are removed. An override or a `ProviderConfig` with a window and no output limit no longer gets a quarter of the window as its output.
- `providers::catalog`, which assumed 8,192 tokens for any `llamacpp` model, is removed. A model the provider doesn't know and no override names is unknown (`model_info` gives `None`).
- An Anthropic request with no `max_tokens` asks for the model's `max_output`, and fails before it is sent with `ErrorKind::InvalidRequest` when that is unknown too. `anthropic::DEFAULT_MAX_TOKENS` (32,000) is removed.
- An error tool result goes to Chat Completions and the Responses API as it is, without the `Error: ` the providers put in front of it. Those APIs have no error mark, so an app that wants the model to read a failure as one words it in its `ToolResult` hook.
- The providers send each request once and retry nothing; retrying is the app's, in a `ModelError` hook such as `kit::retry()`. A `retry-after` the API sent is reported as `ProviderError::retry_after`, and a 408 is a `Network` failure.

#### Added

- `CacheTtl` and `cache_ttl` on `Anthropic`, `Compat` and `ProviderConfig`: how long marked prompts stay cached, sent only when set.
- `ReasoningSummary` and `Responses::reasoning_summary`.

### manifatura-kit

#### Breaking

- `Subagent::new(name, description)` is the one way to make a subagent, and runs the calling session's own agent, a fork. `Subagent::agent(|parent| …)` builds its agent from that one when each task starts (its env, hooks and tools, on its current model and effort): starting from the parent keeps its env and hooks, and `move |_| agent.clone()` runs an agent of its own. `like_parent`, `shaped`, `shape`, `model`, `effort`, `with` and `max_steps` are removed: each is a line of `agent`. A subagent given an agent directly no longer falls back to the runtime's env unseen.
- A subagent has no step limit unless it is given one: `Task::default_max_steps` and `DEFAULT_MAX_STEPS` are removed. `task::budget(n)`, added in `agent`, caps it and keeps the last step for its report; a definition's `max_steps` adds it.
- No `subagent` custom record at the start of every child, and no `task::CUSTOM_KIND` or `task::parent`: the child's lineage holds its parent and the task call (`manifatura::lineage`).
- `Request` carries `root`, the top-level session a subagent's request comes from, and `asked_ms`, when it was asked. Code that builds a `Request` with a struct literal needs both; `Request::new` sets `root` to the session.
- `Approvals::pending` lists requests in the order they were asked, as its documentation said; it sorted them by id.
- `denial` is removed. `approve` denies with the answer's reason as given (`ToolFailure::Denied { reason }`), and the agent's `ToolResult` hook words it.

#### Added

- `tool_failures()`: a `ToolResult` hook that words each `ToolFailure` for the model (an unknown tool lists the tools, invalid input gives the parser's message, a denial its reason). A hook added before it can word some failures its own way.
- `Definition::agent(parent)`: the agent a definition describes, built from the parent's, for a host that builds more of a subagent itself.
- `ContextFiles::nested(paths)`: hooks that find `AGENTS.md` files in the directories the agent reaches after the session starts, below the working directory or in another repository, and send each new one to the model once, as a note. The app names the paths each tool call touched, as a `Touch::Read` or a `Touch::Change`; a session started inside a repository sends another repository's files only after a change there, and after a read points at them in one line. Paths are compared without `.` and `..`. What was searched is kept in session state and forgotten after a compaction.
- `catalog_with(describe)`: `catalog()` with a line about what each namespace of deferred tools reaches, such as an MCP server's systems and hosts, in what `find_tools` says the catalog holds. `describe` is asked at each step, so it can follow what is connected.
- `Approvals::watch`: the requests waiting and the approval events from that moment, taken together, so a client misses and repeats nothing.
- `Request::from_hook(cx, action)`, which names the session and its root; `approve_by` and `manifatura-policy` use it.
- `kit::retry()` and `kit::Retry`: a `ModelError` hook that retries rate limits, the provider failing on its side and network failures, whether the request failed or the stream broke mid-reply (three retries from about 2 s by default). Waits are jittered, honour the provider's `retry_after` up to the longest wait, and an abort during one ends the turn.
- `compaction::SUMMARY_PREFIX`: `Summarizer` starts its summaries with it, the framing core used to add.
- `tokens::Chars`: a token `Estimator` that counts about 3.5 characters a token, for `Agent::estimator`. `compaction` counts with it.
- `kit::max_steps(n)` and `kit::MaxSteps`: ends a turn that makes more than `n` model calls since the last prompt or a person's steer, as `Error::Stopped` with kind `"max_steps"` and data `{"limit": n}`. A hook's steer or continuation doesn't start the count again, and a retried call counts. `MaxSteps::count` gives a session's count to other hooks. `Task` applies it to each child, and its last-step note reads the same count.

#### Fixed

- A request whose asker goes away unanswered (its session closed, its call dropped) is cancelled, with `ApprovalEvent::Cancelled`, rather than waiting forever.

### manifatura-policy

#### Changes

- A person's denial reaches the `ToolCall` and `Authorize` hooks with their reason as given, without kit's "the user denied this call" wording; the agent's `ToolResult` hook words it.

### manifatura-tools

#### Breaking

- `ExecEvent::Started` carries `info`, the command's whole `ProcessInfo`, in place of `id` and `command`.
- `Exec::types_into_escalated` takes the tool's name and input (`types_into_escalated(&call.name, &call.input, session)`) in place of a `ToolCall`, as `is_escalation` does, so a policy can ask it about an action.

#### Added

- `Local::inherit_env` chooses which of this process's variables commands start from: `Inherit::Core` (the default, as before), `Inherit::All` or `Inherit::None`. `Local::exclude_env` keeps variables from commands by name or pattern, and `pass_env` now takes patterns too (`UV_INDEX_*`). `TMPDIR` is still the env's scratch directory.
- `Exec::watch`: the commands kept for every session and the exec events from that moment, taken together, so a client misses and repeats nothing.
- `ExecEvent::Backgrounded`, sent once when a call returns while its command still runs, and `ProcessInfo::background`. A client no longer reads "Process running with session ID" out of tool output.
- `ProcessInfo::root`, the top-level session a subagent's command runs for. `ExecEvent` and `ProcessInfo` are `Serialize`.
- `web_fetch` (the `fetch` feature, `tools::fetch::WebFetch`): a web page by URL, as Markdown, a part at a time with `offset`. It upgrades `http` to HTTPS, reads 10 MB at most, and never connects to a loopback, private or link-local address, checking the addresses it connects to (`WebFetch::private_hosts(true)` allows them, and its description then says so). It follows redirects itself and asks the hooks before one to another host, as `Authorize<Redirect>`, so a policy decides it as a fetch of where it goes.

#### Fixed

- `Local`: a dropped `Process` stops its command and everything it started. Before, a command run with `exec` kept running, and a program from `spawn` left what it started.

## 0.11.0

### manifatura-core

#### Breaking

- `hook::Decision`, the answer to a `ToolCall` hook, is now `hook::ToolDecision`, named for its event as `CompactDecision` is, and apart from a policy's decisions.

#### Changes

- `HookEvent` is no longer sealed, and its `keep`, `next` and `finish` are documented: an app can define hook events of its own, and run their hooks from a tool or a hook with `ToolCx::run` or `HookCx::run`.
- `hook::Authorize<T>` asks the hooks whether something may happen, with what is about to happen as `T`, from a tool (`ToolCx::authorize`) or a hook (`HookCx::authorize`). Each `T` gets its own hooks; every hook must allow (`Authorization::Allow`), the first `Authorization::Deny(reason)` decides, and with no hook it is allowed.
- `Event::ActionResult::duration_ms` no longer counts the time a tool waited on the hooks it asked, such as a person answering.

### manifatura-kit

#### Breaking

- `Request` asks about an `Action` (`request.action`) in place of a `ToolCall` (`request.call`). An `Action` is a tool call (`Action::from(&call)`, with its `call_id`) or one an app names (`Action::new("connect", input)`), with an `alias`, a `summary` to show a person, and the `grants` the code asking proposes. `Request::new` takes either.
- `Request::remember: Option<String>` is now `Request::grants: Vec<String>`, one per grant, set with `Request::grants`.
- `Approvals::gate(when, scope)` is now `Approvals::approve_by(when, scope)`, as the `approve_by` it mirrors.
- The custom `approval` record names the action (`"action"`) in place of `"tool"`, and has a `call_id` only for a tool call. `record` takes the `Action`.

### manifatura-policy

#### Breaking

- Rules decide actions, a tool call or anything an app asks to authorize, by name and by the resources they act on. `Rule { action, resource }` (`Rule::action`, `Rule::resource`) replaces `Rule { tool, command }`; a pattern is kept as written (`exec_command(git commit:*)` prints as it reads) and matched by the action's resources.
- `Effect` replaces `Decision`; `Entry::effect` and `Verdict::effect` replace `decision`, and `Verdict::grants` replaces `remember`.
- `Policy::decide`, `denies_tool`, and the functions given to `when`, `when_named`, `guard` and `limit` take an `Action` (`manifatura_kit::Action`, re-exported); the tool's alias moves from `Context` to `Action::alias`.
- `Policy::command_tool(tool, field)` is now `Policy::resources(tool, Resources::shell(field))`.
- Renamed: `tool_default` to `default_for`, `remember_in` to `grant_in`, `on_remember` to `on_grant`, `remember_tools` to `grant_whole`, and `hooks` to `tool_calls`. `Rules::grants`, the `allow` rules `restrictions` leaves out, is now `Rules::allows`, as a grant is a remembered answer.

#### Changes

- `Resources` says how an action's resources are read and matched, set per action with `Policy::resources`: `Resources::shell` (`exec_command`'s, as before), `Resources::glob` for paths, `Resources::host` for the host of a URL, or `Resources::new(read, matches)` with `.grant(f)`. `Policy::resource_actions` lists the actions that have them.
- `Policy::authorize(&approvals, |t: &T| action)` applies the policy to `hook::Authorize<T>`, as `tool_calls` does to tool calls.
- A question offers the grants the code asking proposes (`Action::grant`) when they would allow the action next time.

### manifatura-tools

#### Breaking

- `exec::is_escalation` takes the tool's name and input (`is_escalation(&call.name, &call.input)`) in place of a `ToolCall`, so code that decides other shapes of call, such as a policy's actions, can ask it too.

## 0.10.0

### manifatura-core

#### Breaking

- `Event::MessageAppended` carries `call: Option<ModelCall>` (the model, its usage and timing) in place of `usage`.
- `Usage` is no longer `Copy`: it has `cost` (what the provider says the call cost, in picodollars), `tier` (the service tier the provider says it ran at, such as `fast` or `priority`) and `cache_write_long` (the part of `cache_write` kept for the longer cache lifetime). manifatura prices nothing: these come only from the provider. Adding usages adds the costs reported and keeps a tier only while every call shares it.

#### Changes

- Each model call is recorded beside its reply as `Record::ModelCall`: its model, usage and `Timing` (milliseconds to the first token and to the end of the response). A call stopped partway is recorded too when the provider reported any usage.
- `Event::ActionResult` has `duration_ms`: how long the call ran, after any approval.
- `SessionStatus::context_tokens` is the number `Event::StepStarted` gives, measured up to the last reply and estimated after it. It is updated as soon as a reply is recorded, and is still measured after reopening a session or moving to another branch. Before the first request it counts the agent's tools too.

### manifatura-providers

#### Changes

- A call's `Usage` has what the provider reports beyond tokens: OpenRouter's `cost` (in picodollars, read exactly from the number it sends), the service tier (Anthropic's fast mode as `fast`, else its `service_tier`; OpenAI's and OpenRouter's `service_tier`), and Anthropic's one-hour cache writes as `cache_write_long`.

## 0.9.0

### manifatura-core

#### Breaking

- `Session::set_reasoning` takes an `Option<Effort>`: `None` goes back to the model's default effort, over the agent's, and sends none. `Record::ModelChange`'s `reasoning` is an `Option<Option<Effort>>` (absent leaves it unchanged, `null` is the default), and `SessionStatus::session_reasoning` says which.

## 0.8.0

### manifatura

- `examples/container-env.rs` is an `Env` for a Docker container, through the `docker` CLI: the file tools and `exec_command` run in the container, and killing a command stops everything it started there. Its tests drive the tools with `testing::ScriptedProvider`. The new [environments guide](docs/environments.md) explains writing an `Env` with it: paths, file operations and their error kinds, commands, stopping them, and testing.
- The `providers-openai` feature covers OpenAI and OpenRouter as well as other OpenAI-compatible servers.
- New feature `providers-anthropic` (off by default): `manifatura::providers::anthropic`, Anthropic's Messages API.
- Every crate takes tokio 1.40 or later, down from 1.53.3, so a program on an older tokio can add manifatura without upgrading it.

### manifatura-core

#### Breaking

- The session format starts again at version 1 (`RECORD_VERSION`) while the API settles. Sessions written by 0.7 (version 2) are refused as written by a newer manifatura, and a thinking block's `signature` from before 0.8 is not read.
- `ModelInfo` describes a model, not just its limits: it has an `id`, a `name`, `reasoning` and `images`, is `#[non_exhaustive]`, and is no longer `Copy`. Build one with `ModelInfo::new(id, context_window, max_output)` and its setters in place of a literal.
- An effort the model does not take fails the step with `ErrorKind::InvalidRequest` before the request is sent, when the provider's `model_info` lists the levels the model takes. A request with no effort is always sent, and the model reasons at its default.
- `Content::Thinking`'s `signature: Option<String>` is now `native: Option<Native>`: provider state that records the model that wrote it and goes back only to that model. Providers build it with `Native::new(data)` and read `native.data`.
- `Content` has a new variant, `EffortChange`: match it, or use `..`, where `Content` is matched exhaustively in a crate's own code.

#### Changes

- `Reasoning` says which efforts a model takes: `Efforts(levels)`, `Unknown` or `None`. `Reasoning::fit` gives the nearest level a model takes, `Reasoning::least` the least, and `ModelInfo::check` whether a request's effort is allowed.
- `Provider::models` lists the models a provider serves, asking the API where it can. Its default lists none.
- `ModelRef` names a model as `provider/model-id#effort`, parsed at the first `/` and the first `#` after it, so a gateway's model ids keep their slashes.
- `Effort` is ordered, from `Off` to `Ultra`.
- Requests keep a reasoning block's provider state only for the model that wrote it. Sent to another model, the block keeps its readable text, and a block with neither is left out, so a session can switch models and providers without the API refusing another's signature.
- An effort changed after a conversation began reaches requests as a `Content::EffortChange` after the message it followed, for providers that can change effort mid-conversation without losing their prompt cache. The session stores no marker: it is rebuilt from the session's model changes, so every request, after a reopen too, has it in the same place.
- `testing::ScriptedProvider::model` serves a model's `ModelInfo`.

### manifatura-kit

- `compaction::Summarizer` asks for the least effort the model takes (`Reasoning::least`), not always `Effort::Off`, which some models refuse; for a model whose levels are not known it sends none.

### manifatura-providers

#### Breaking

- `Models` is shared: its clones see the same providers. `Models::set`, `remove`, `set_default` and `set_override` change it through `&self`, so an app can connect a provider while sessions use it. `Models::names` returns a `Vec<String>`.
- `Models::configure` registers through `&self` and returns `Result<(), ModelsError>`; call it on the registry instead of chaining it.
- `ProviderConfig`'s `kind` is now `api`, and `Kind` is now `Api`, which is `#[non_exhaustive]` and has `OpenRouter`. `ProviderConfig` is `#[non_exhaustive]`: build one with `ProviderConfig::new(api)` or from a config file.
- `Models::with_info` is replaced by `Models::with_override` and `set_override`, which take a `ModelOverride`: each field set replaces what the provider says of a provider's models or of one model.
- `responses::Responses` keeps encrypted reasoning in `Content::Thinking`'s `native`, and sends it back only to the model that wrote it.

#### Changes

- `Models` lists every registered provider's models through `Provider::models`, as `provider/model-id`, and `Models::model_info` asks the provider before its own table.
- `Models` refuses an effort the model does not take before routing the request.
- `Models::list` gives each provider's models, or the error that kept it from listing them.
- `compat::Compat` says how an OpenAI-compatible server differs from OpenAI's API: the output limit's field, how effort is sent, whether `reasoning_details` go back, and which models get `cache_control` markers. Set it with `OpenAi::compat`, or `compat` in a `ProviderConfig`.
- `OpenAi::openrouter(key)` is OpenRouter, with `Compat::openrouter()`. `ProviderConfig`'s `api = "openrouter"` does the same, and `from_env` registers `openrouter` when `OPENROUTER_API_KEY` is set and `openai` when `OPENAI_API_KEY` is.
- `OpenAi::header` adds a header to every request, as OpenRouter's attribution headers.
- `OpenAi` lists a server's models (`Provider::models`): OpenRouter's limits, input modalities and reasoning levels, vLLM's `max_model_len`, llama.cpp's context size from `/props`, and its `.gguf` file name. What the server does not say is filled in, and `model_info` answers from the listing.
- `OpenAi` counts cache writes OpenRouter reports (`prompt_tokens_details.cache_write_tokens`) in `Usage::cache_write`, and maps an error in the stream by its `code`.
- `ProviderConfig` takes `headers`, `compat` and `models`, overrides by model id.
- New, behind the `anthropic` feature (off by default): `anthropic::Anthropic`, a provider for Anthropic's Messages API. It caches the prompt by default, marking the last tool, the system prompt and the latest message, and reports what the cache served and stored in `Usage::cache_read` and `Usage::cache_write`; `Anthropic::cache(false)` turns that off. A request's effort turns on adaptive thinking; with none, the request asks for nothing. Thinking blocks go back with their signatures to the model that wrote them. `Anthropic::base_url` and `Anthropic::header` change where it sends and what it adds.
- `anthropic::model_info` knows current Claude models' limits and the efforts each takes, so the registry refuses `Off` where thinking cannot be turned off; Claude Sonnet 5.5 takes it as thinking `between_tools`. `Anthropic` lists `/v1/models` with those efforts.
- `Anthropic` sends an effort changed mid-session as a per-message effort on the models that take one, so the prompt cache holds.
- `ProviderConfig`'s `api = "anthropic"` configures Anthropic's API, and `from_env` registers `anthropic` when `ANTHROPIC_API_KEY` is set (with the `anthropic` feature).

## 0.7.1

### manifatura-core

- A new session is stored with its first record. Opening one and reading it (`history`, `path`, `lineage`) no longer writes its header, and its store is claimed only when the session is first written. A session the store already has is still claimed when it is first read.

### manifatura-snapshots

- Snapshots taken at once in one checkout no longer fail on git's `index.lock`: `take` waits for the other, up to a few seconds, and `restore` uses an index of its own.

### manifatura-store

- `JsonlStore` removes a session's `.lock` file when it lets the session go, instead of leaving one behind for every session ever opened.

## 0.7.0

### manifatura

#### Breaking

- The `subagents` feature and `manifatura::subagents` are gone: the `task` tool is `manifatura::kit::task`, behind `kit` (on by default), and agent definitions are `manifatura::kit::agents`.

### manifatura-core

#### Breaking

- `manifatura-agent` is now `manifatura-core`: depend on `manifatura-core` and write `manifatura_core::` in place of `manifatura_agent::`. Nothing else changes, and code that uses the `manifatura` facade is unaffected. `manifatura-agent` is no longer published.
- `Record::Header` has a `lineage` field: add `lineage: None` where you build one, or `..` in patterns. `SessionMeta` has a `lineage` field too.

#### Changes

- Sessions can start sessions: `Session::child(&agent)` from the app, `ToolCx::child(&agent)` from a tool, `HookCx::child(&agent)` from a hook. A child is an ordinary session in the same runtime and store, whose header records its `Lineage` (`parent`, `root`, `depth`, `origin`, `turn`); a child started from a tool or a hook is aborted with the turn that started it. `Session::lineage`, `HookCx::lineage` and `ToolCx::lineage` read it, `HookCx::root` and `ToolCx::root` give the top-level session, `SessionMeta::lineage` lists it, and `lineage(entries)` reads it from a session's entries.
- `Store::claim` and `Store::release`: a session claims its store when first used and releases it when its last handle is dropped, so a store that several processes share can let one write a session at a time. Both have defaults that do nothing. `StoreError::conflict` and `StoreError::is_conflict` say that a session is another's to write.
- `HookCx::agent` returns the session's agent, e.g. to start a child like it.
- `Session::branch` records the choice as a `Record::Branch`, so a session reopens on the branch it was left on, even when nothing was sent after the switch. Sessions written before open as they did. `RECORD_VERSION` is 2: earlier versions of manifatura cannot read a session that holds a `Branch` record, and opening a session written by a newer version fails with an error saying so.
- A session adds entries to its context only once the store has them. When an append fails, the session reads the store again before its next job, so the next entry never follows one the store does not have, and reopening the session shows what the live one did.

### manifatura-kit

#### Breaking

- `manifatura-subagents` is now part of this crate, and is no longer published:
  - `manifatura_subagents::{Subagent, Progress, TASK_TOOL, CUSTOM_KIND, parent, DEFAULT_MAX_STEPS, DEFAULT_MAX_RESULT_BYTES}` are in `kit::task`, and `Subagents` is `kit::task::Task`, with the same methods, `run` included.
  - `Definition` and `keep_tools` are in `kit::agents`.
  - `DEPTH_KEY`, `AGENT_KEY` and `root` are gone. A child's depth, parent and root are in its lineage: `cx.lineage()`, `cx.root()`, `Session::lineage`. A hook reads its subagent's name with `cx.agent_name()`.

#### Changes

- `task` children are core child sessions (`ToolCx::child`, or `Session::child` for `Task::run`), so their lineage names the parent, the root, the depth and the task call. `task::parent` reads the lineage, or the `subagent` record of a session written before.
- `agents::split_frontmatter` splits a Markdown file into its YAML frontmatter and body.

### manifatura-policy

- `Policy::session_tree(|cx| cx.root().to_string())` shares "always" answers across a session and its children, using the core's lineage.

### manifatura-snapshots

- `Snapshots::diff(env, from, to)` lists how one snapshot differs from another. With a snapshot taken just before a restore as `from`, it previews the restore without another snapshot, and that snapshot is the recovery point that undoes it.
- A child session's turns take no snapshots, whatever started it: they work in the parent's files. Before, only subagents' turns were skipped, by their `subagents.depth` state.

### manifatura-store

- One process writes a session at a time: `JsonlStore` holds a lock on `<session-id>.lock` (`JsonlStore::lock_path`) while it writes a session, and another process that opens it, appends to it or deletes it gets a `StoreError::conflict` naming the process that holds it. Loading and listing need no lock.
- `JsonlStore` mends a file after a write fails partway, before its next append, instead of writing onto the torn line.

## 0.6.1

### manifatura-policy

- `Policy::guard(name, when)` asks about the calls `when` picks whatever the rules allow: only a `deny` rule decides before it, and its question gives `name` as the reason and offers no rule to remember. `Verdict::guard` names the guard that asked, and `Policy::guards` lists them.

### manifatura-skills

- `SkillSet::hooks` answers a call for a skill already loaded in the session with a one-line note instead of its instructions again, and forgets what was loaded after a compaction.
- The `skill` tool's guideline asks for a skill only when the task clearly is what it does, and says a loaded skill stays in force.

## 0.6.0

### manifatura-agent

- `HookCx::agent_name` returns the name of the agent the session runs, so a hook can treat one agent's sessions differently.

### manifatura-kit

- `Request::agent` names the agent making a call.
- `Request::places` lists where a remembered answer may be kept, and `Answer::AllowAndRememberIn(place)` keeps it in the named one. `Answer::AllowAndRemember` keeps it in the first.
- `tool_alias` gives the name rules and lists use for a tool from an MCP server, `mcp__<server>__<tool>`; `tool_matches` and `name_matches` match patterns (`*` for any run of characters) against a tool's name or alias.

### manifatura-policy

#### Breaking

- `Policy::rules` takes the source the rules come from first: `Policy::rules("config.toml", &rules)`.
- `Policy::decide` takes a `Context` in place of the session: `policy.decide(&call, Context::new(&session))`. `Policy::decide_with_alias` is gone; use `Context::new(&session).alias(name)`.
- The functions given to `when`, `when_named` and `limit` take the call and a `Context` (`.when(|call, cx| …, decision)`) in place of the session.
- `Policy::hooks_when` is gone: `Policy::hooks(&approvals)` applies the policy to every tool, deciding each by its alias too (`kit::tool_alias` unless `Policy::tool_alias` gives another).
- `Policy::on_remember` takes a closure of the rule and the place chosen: `.on_remember(|rule, place| …)`.
- `Policy::list` returns `Entry` values (`rule`, `decision`, `agent`, `source`) in place of `(Rule, Decision)` pairs, and `Verdict::rule` is an `Option<Entry>`. `Verdict` is `#[non_exhaustive]`.
- `Rules` has an `agents` field and rejects unknown keys: add `..Rules::default()` to struct literals.
- `Policy::allow_read_only` and `shell::read_only` are gone: a command line is allowed only when a rule allows every command in it, never for only reading. What may run is the tools, the environment (such as a read-only sandbox) and the rules.

#### Changes

- Rules under `[agents.<name>]` apply only in sessions of the agent with that name. The policy hook reads the agent from `HookCx::agent_name`.
- Rules from several sources are checked together, deny first, so a `deny` in any source beats an `allow` in another. Each `Entry` keeps its source, and denials and questions name the rule with its agent and source.
- `Rules::restrictions` keeps only the `ask` and `deny` rules, for a source that may not grant; `Rules::grants` lists the `allow` rules it leaves out.
- `Policy::limit(source, when)` keeps a source's `allow` rules from applying to the calls `when` picks; its `ask` and `deny` rules still apply. `Policy::remove_source` drops a source's rules from a policy in use, and `Policy::replace_source` swaps them for others under one lock.
- `Policy::remember_in(place, source)` offers a place to keep remembered rules in each question, the first added by default, and `on_remember` hears which was chosen. A rule remembered there joins as that source at once, and a question leaves out a place whose source a `limit` keeps from allowing the call.
- `Policy::remember_tools` lets a tool call that asks, with no rule deciding it, offer a rule for the whole tool by its alias.
- `Policy::session_tree` makes an "always" answer hold across a tree of sessions, such as a session and its subagents (`subagents::root`). The questions name the agent asking.
- `Policy::denies_tool` says whether a `deny` rule refuses every call of a tool, and `Policy::hide_denied()` is a `Step` hook leaving such tools out of every model call, deferred ones included, worked out again at each step.
- `Policy::when_named` names a default, and `Policy::defaults` lists the named defaults and the overall default, for showing what decides calls no rule does. `Decision` displays as `allow`, `ask` or `deny`.

### manifatura-subagents

#### Breaking

- `Subagent::tools`, `Subagent::allowed_tools` and the refusal of other tools at call time are gone; `Subagent::with` takes only the model and effort. Frontmatter with an unknown key is an error.
- `Subagent::from_definition` makes an agent of its own by default: the body is its instructions, not a brief. Add `fork: true` to a definition to keep running the calling session's agent with the body as its brief.
- `Access`, `Definition::access` (`access: read_only`), and `Subagents::with_read_only` are gone: what a child may do is the tools and environment its agent has and the host's rules. A definition with `access` is an error, as any unknown key.

#### Changes

- `Subagent::shaped(name, description, shape)` builds the child's agent from the calling session's agent when each task starts, with its hooks and current tools; `Subagent::shape` replaces a subagent's agent the same way, for a host that builds a definition's prompt itself.
- A definition's `tools` lists the only tools the child has, as patterns (`mcp__<server>__*` for an MCP server's tools, matched by `kit::tool_matches`); the others are left out of its agent, never offered. `keep_tools` applies such patterns.
- A definition's `fork` runs the calling session's own agent with the body as its brief, and `agents_md` (default `true`) tells a host whether to include its project instructions; `tools` and `agents_md` are errors with `fork`. `rules` is passed through for the host, such as `manifatura-policy`'s agent rules.
- `root(cx)` names the top-level session a hook's session descends from, so hooks can treat a session tree alike.
- The `task` tool's guideline tells the calling agent to keep what a report found that decides its answer, such as a table of what was affected, counts, first-occurrence times and identifiers, instead of reducing it to a phrase.

## 0.5.1

### manifatura-agent

- `ToolCx::custom` records custom data from a tool, saved as `Record::Custom` after the batch's tool results. It never enters the context, so a tool can keep what the model does not need, such as a diff for a transcript.
- `Event::Custom` reports each custom record a hook or tool writes, so a live UI sees it without reading the store. A tool's comes as its call ends, before `Event::ActionResult`.
- `Entry::history` returns the saved conversation on a session's latest branch from its entries, without opening a live session.

### manifatura-kit

- `Titler::suggest` asks for a session title without saving it as the session's label; `Titler::label` still saves it.

## 0.5.0

### manifatura

#### Breaking

- `manifatura::exec` and the standalone `manifatura-exec` crate move to `manifatura::tools::exec` (`manifatura_tools::exec` for direct imports). Use the `tools` feature instead of `exec`, and enable `pty` when `Local` needs interactive terminals.

#### Changes

- New feature `mcp-oauth`, for `manifatura::mcp::oauth`.

### manifatura-agent

#### Breaking

- `SessionMeta` gains `label`, the session's last label, and is `#[non_exhaustive]`, so later fields break nothing: build one with `SessionMeta::new(id)` and set its fields, or with `session_meta`.

#### Changes

- `Env::spawn` starts a program that keeps running, with its standard input, output and error as pipes (`SpawnSpec`, `Spawned`), for servers spoken to over stdio. The default refuses, so envs that don't need it need no change; `Arc<E>` passes it through.
- `session_meta` reads the last `Record::Label` from the entries it is given, and `MemoryStore::list` lists it.
- `Store::delete` removes a session; its default refuses, so stores that keep sessions for good need no change. `MemoryStore` deletes.
- `Tool::with_remote_origin` and `Tool::remote_origin`: a remote tool keeps its server and original name, whatever name the model sees it under.

### manifatura-auth

- `Login::paste` and `Paste::submit`: a sign-in can finish with the address the browser ended on, pasted by the user, for when the browser runs on another machine and cannot reach the loopback callback. An address from another sign-in is refused, so the user can paste again.

### manifatura-kit

- `Titler` and the `title` module: a model names a session from its first request (at most 36 characters unless `max_chars` says otherwise, low effort, Codex's instructions, `title::title_prompt`), kept as its label; when the model fails, the request's first line (`title::first_line`) is. `Titler::label` returns a `Title`, `Generated` or `FirstLine` with why the model's was not used.

### manifatura-mcp

#### Breaking

- `ServerConfig` gains `oauth`, so code building it without `..Default::default()` must add it.
- `McpServer::start` fails with a `StartError` instead of a `String`; its `needs_sign_in` tells a server that asks for a sign-in (HTTP 401 or 403) apart from one that failed. It converts into a `String`, so `?` in a function returning `Result<_, String>` still works.

#### Changes

- `oauth`, behind the new `oauth` feature: signing in to servers that ask for OAuth, as the MCP specification describes. `oauth::login` discovers the authorization server, registers the app (or uses `OAuthConfig::client_id`) and waits for the browser at a loopback port, or for the address the browser ended on through `Login::paste`. The tokens go to a `TokenStore`, refreshed as they expire: `Tokens` keeps each server's with its URL in one owner-only file, and apps can implement the trait for their own storage. `McpServer::start_signed_in` starts a server with them, and `TokenStore::remove` signs out. Its functions fail with `oauth::Error`.
- `OAuthConfig::client_metadata_url` signs in with a published Client ID Metadata Document, and `OAuthConfig::redirect_path` sets the loopback callback's path (`oauth::validate_redirect_path` checks one).
- HTTP servers negotiate the protocol version they answer with.
- `McpServer::start_in` starts a local server through an `Env`, in its sandbox if it has one, with the env's environment and the server's `env`; the process stops when the last handle is dropped.

### manifatura-policy

- `Policy::decide_with_alias` matches rules against a second name for the call, such as an MCP tool's `mcp__<server>__<tool>`.
- `Policy::hooks_when` applies the policy only to the tools it selects, for hosts that ask about some calls another way.

### manifatura-sandbox

- `Sandbox::read_only` confines commands to inspection: no writes, no network, no terminals and no asking to leave the sandbox. On macOS Seatbelt enforces it.
- `Sandbox::spawn` runs the program in the sandbox, as `exec` runs a command: writes, network and read-only as the sandbox is set up.

### manifatura-store

- `JsonlStore::delete` removes a session's file and its label.
- `JsonlStore` keeps a session's latest label in `<id>.label` beside its file, and `list` reports it as `SessionMeta::label` without reading the session; `JsonlStore::label_path` names the file.

### manifatura-subagents

- `Access` and `Definition::access` (`access: read_only` in Markdown): a ceiling on a subagent's tools that its descendants inherit. `Subagents::with_read_only` installs the host's read-only env and tool policy; without it, a read-only subagent cannot start.
- A subagent's `tools` grant matches an MCP tool by its server and original name, `mcp__<server>__<tool>`, whatever name the model sees it under.
- `Progress::status`: the child session's own status, with its resolved model and effort.

### manifatura-tools

#### Breaking

- `file_tools()` replaces `all()` and offers `read`, `grep`, `glob` and `apply_patch`. `apply_patch` replaces the `edit` tool; updates match the current file by context rather than checking the time of the last read. `read()` and `apply_patch()` no longer take a `FileTracker`.
- The `bash` tool and its default policy entry are removed. Register `exec::Exec::tools()` on a shared `Exec` handle for `exec_command` and `write_stdin`.

#### Changes

- `Local::spawn` runs the program with `Local`'s allowlisted environment, in its own process group, stopped when its handle is dropped or killed.

## 0.4.0

### manifatura

#### Breaking

- `manifatura::models` is now `manifatura::providers`, and the feature `models-openai` is now `providers-openai` (still on by default).

#### Changes

- New features: `providers-responses`, `auth`, `exec`, `sandbox`, `policy` and `snapshots`, one per new crate.

### manifatura-agent

#### Breaking

- `SessionStatus` is `#[non_exhaustive]` and gains `session_model` and `session_reasoning`, what the session itself recorded, apart from what it inherits from the agent.
- `Content::Text` gains `phase: Option<Phase>`, what the text is for (`Commentary` while the model works, `FinalAnswer`), so patterns need `..` and new blocks `Content::text("…")`. `StreamEvent::MessageStarted` and `Event::MessageStarted` carry it as each message begins, so a client can show updates and the answer apart while they stream.
- `ToolSpec` is `#[non_exhaustive]`: build one with `ToolSpec::new(name, description, input_schema)` or `ToolSpec::text(name, description, grammar)`.
- `ExecSpec` gains fields (`tty`, `unsandboxed`), so code building it without `..Default::default()` must add them.

#### Changes

- `Agent::with_instructions`, `with_tool` and `without_tool`, to rebuild an agent for the sessions opened after a change.
- Text tools. `ToolBuilder::run_text` makes a tool whose input the model writes as free text, optionally constrained by `ToolBuilder::grammar` (`Grammar::lark`, `Grammar::regex`). `ToolSpec::format` says how input is written (`ToolFormat::Json` or `ToolFormat::Text`); a text tool's schema is an object with one string field, `input` (`TEXT_INPUT`, `text_input_schema`), and its calls reach hooks as `{"input": text}`, so providers without free-form tools run it too.
- More for commands in `Env`. `ExecSpec::tty` (a `TtySize`) runs a command in a terminal; `Process::take_input` hands out its input (`ProcessInput`) and `Process::interrupt` sends Ctrl-C (`SIGINT`; by default it kills). `Env::read_range` reads part of a file, so output is read a piece at a time where it is written. `ExecSpec::stderr` may name the same file as `stdout`.
- `ExecSpec::unsandboxed` asks an env with a sandbox to run the command outside it; an env without one ignores it.
- `Effort` gains `XHigh`, `Max` and `Ultra` (the levels some OpenAI models have), `Effort::ALL` and `Effort::parse`.
- `Session::path`, the entries of the current branch, and `Session::history_so_far`, the current branch's messages as recorded, read without waiting for a turn in progress.

### manifatura-auth

- New, as `manifatura::auth` behind the `auth` feature (off by default): signing in to model vendors. `openai::SignIn` is OpenAI's Sign in with ChatGPT: dynamic client registration, a loopback callback on `127.0.0.1`, tokens in an owner-only file refreshed across processes under a lock, the plan's models, and a `Responses` provider on the user's plan. Each `Model` carries the plan's catalog: its `context_window`, `default_effort` and the `efforts` it accepts, with their descriptions. `examples/sign-in.rs` shows it.
- `openai::Model::new`, a model known only by its id.

### manifatura-exec

- New, as `manifatura::exec` behind the `exec` feature (off by default; it turns on terminals for `Local`): `exec_command` and `write_stdin`, in the shapes of OpenAI's Codex. A command still running after its yield time keeps running under a session ID; `write_stdin` polls it, types into its terminal or interrupts it, and returns only new output, its beginning and end when long. `Exec::hooks` notes background exits for the model, and `Exec::subscribe`, `processes` and `kill` serve an app. Each session keeps 64 commands at most, and dropping the `Exec` kills them.
- `Exec::escalation` adds Codex's `sandbox_permissions` and `justification` to `exec_command`, so the model can ask to run a command outside the sandbox; `is_escalation` picks those calls out for an approval hook, `ProcessInfo::escalated` marks them, and a sandboxed command that fails as a sandbox would make it fail gets a hint.
- `Exec::types_into_escalated`, for a policy to ask before the model types into a command running outside the sandbox.

### manifatura-kit

- `Approvals`, pending approval requests answerable from any client. A hook asks (`Approvals::ask`, or the `gate` bundle) and waits; clients follow `subscribe` (`ApprovalEvent::Requested`, `Answered`, `Cancelled`) or `pending` and answer by id, the first answer winning. A `Request` carries the session, the call, its scope, a reason and what "allow and remember" keeps; answers are recorded as custom `approval` records. `Answer` gains `AllowAndRemember` and `allows`, and is serialisable.
- `compaction::drop_old_results` and `DropResults`, a `Context` hook that leaves the results of older turns out of what is sent and drops a long turn's oldest results in batches, so the prompt cache keeps working.

### manifatura-policy

- New, as `manifatura::policy` behind the `policy` feature (off by default): allow, ask and deny rules for tools (`mcp__github__*`) and shell command prefixes (`exec_command(git commit)`), from code or a config file (`Rules`). Command lines are split with tree-sitter-bash into the simple commands they run (`policy::shell`); deny rules see inside substitutions, a line is allowed only when every command is allowed or read-only, and opaque lines never are. Defaults decide the rest (`when`, `tool_default`, `default`). `Policy::hooks` asks through `Approvals`, offering the rules that would allow the line next time, and `on_remember` hands remembered rules to the app.

### manifatura-providers

#### Breaking

- Renamed from `manifatura-models`. Types and functions keep their names (`Models`, `OpenAi`, `from_env`, `ProviderConfig`); see `manifatura` for the facade's module and feature.

#### Changes

- `responses::Responses` (`responses` feature; `providers-responses` in the facade), a provider for OpenAI's Responses API: stateless, with encrypted reasoning sent back, tools optionally grouped in a namespace, and its bearer token from a key or from `Credentials`, a trait for tokens that refresh. It sends the request's `tool_choice`.
- The Responses provider offers text tools as free-form `custom` tools with their grammar, at the top level beside a namespace, and reads and replays `custom_tool_call`s and their outputs.
- `Responses` reads the phase of each message item and sends it back, as OpenAI asks of the models that give one.

### manifatura-sandbox

- New, as `manifatura::sandbox` behind the `sandbox` feature (off by default): `Sandbox`, an env wrapping another whose commands run under macOS Seatbelt. They read anything, write only to the workspace, the scratch directory and `/private/tmp` (never to `.git`, `.agents` or names given to `protect` at the top of the workspace), and have no network beyond ports and `localhost` (`network`, `writable` widen it). The env's own writes follow the same rules. Unsandboxed commands run only with `allow_unsandboxed`. On Linux, commands run under bubblewrap, in their own process and network namespaces (so `localhost` is the sandbox's own); `Sandbox::new` checks that `bwrap` can make a sandbox (user namespaces) and says why when it cannot.

### manifatura-skills

- `Visibility` (on, name-only, user-only, off) and `SkillSet::with_visibility`, `visibility`, `for_user` and `catalog_tokens`: the catalog lists a name-only skill by name alone and leaves out those the model may not load, and the skill tool offers only the ones it may.

### manifatura-snapshots

- New, as `manifatura::snapshots` behind the `snapshots` feature (off by default): a `TurnStart` hook that snapshots the working directory as each turn starts, as a git tree in a repository of its own, and records it in the session; `before` finds a message's snapshot, `Snapshots::changes` lists what differs and `Snapshots::restore` puts the files back. Git runs through the env.

### manifatura-subagents

- A subagent stops after `DEFAULT_MAX_STEPS` (50) model calls unless it sets its own limit (`Subagents::default_max_steps`), keeping the last for its report. A child like its parent runs on the model and effort its parent session uses now; `Subagent::model` and `effort`, and `model` and `effort` in a definition, choose others, and `Subagent::with` applies settings kept elsewhere. Tool names may use `*` (`mcp__github__*`), a deferred tool run through `run_tool` counts as itself, and `find_tools` comes with MCP patterns. `Subagents::list` and `Subagent::allowed_tools` read them back.

### manifatura-tools

- `apply_patch`, an alternative to `edit` in the patch format of OpenAI's Codex (`PATCH_GRAMMAR`): it adds, updates, moves and deletes files in one patch, finds each change by its context lines (exactly, then ignoring whitespace and typographic punctuation), and writes nothing unless the whole patch applies. It is a text tool, available through `by_name` and not in `all()`.
- `Local` merges stdout and stderr given one file, interrupts a command's whole process group, reads ranges by seeking, and runs commands in terminals with the new `pty` feature (on `portable-pty`).

## 0.3.0

### manifatura-agent

#### Breaking

- `ModelRequest` is `#[non_exhaustive]`: build one with `ModelRequest::new(model, messages)` and the setters `system`, `tools`, `max_tokens`, `reasoning` and `tool_choice`, so a call without tools never mentions them and later fields break no caller. Its fields stay public for providers and hooks.

#### Changes

- `ToolCx::agent`, the agent of the session a tool runs in, and `ToolCx::state_map`, every state key as the tool sees it; `Session::agent` and `Session::runtime`; `Agent::hooks_first`, for hooks that must decide before the others; `ModelRequest::tool_choice` (`ToolChoice::Auto` by default, or `ToolChoice::Off` for no tool calls), which `manifatura-models` sends as `tool_choice: "none"`.

### manifatura-subagents

- New, as `manifatura::subagents` behind the `subagents` feature (off by default): a `task` tool that runs a subagent in a child session and returns its report. A subagent is an agent of its own or the calling session's agent with a brief (`Subagent::like_parent`), so it reuses the parent's prompt cache; it can also be written as Markdown (`Definition`). Approvals are shared both ways, nesting is limited (`max_depth`, 1 by default), aborting the parent aborts the child, and child events reach `action.log` and `Subagents::on_event`. `Subagents::run` starts a subagent from the app, as a task call would. `Subagent::tools` (or `tools:` in Markdown) limits the tools a child may call, keeping its prompt; `Subagent::max_steps` caps its model calls and keeps the last for its report.

## 0.2.1

### manifatura

- The README describes skills, the `skills` feature, `manifatura-skills` and the prelude, so the crates.io page matches 0.2.0.

## 0.2.0

### manifatura

- `prelude`, the names most programs use, following the features.

### manifatura-agent

- `ToolBuilder::keep_results` marks a tool whose results stay relevant for the rest of the task (`Tool::keeps_results`, `Tool::with_keep_results`).

### manifatura-kit

- `compaction::trim_results` leaves the results of such tools whole. `SystemPrompt::section` ignores empty text.

### manifatura-skills

- New, as `manifatura::skills` behind the `skills` feature (on by default): Agent Skills. Skills are found in `.agents/skills` (project and home), other directories and built into the app, with project skills taking precedence; `SystemPrompt::skills` (from `SystemPromptExt`) lists them in the prompt, the `skill` tool loads one, and `SkillSet::activation` serves `/name` commands.

## 0.1.0

The first release.

### manifatura

- The facade, with each block behind a feature.

### manifatura-agent

- The loop, fifteen typed hook points, sessions as an append-only tree with branching and compaction, steering and follow-ups, and the `Provider`, `Env` and `Store` traits.

### manifatura-kit

- Approvals with scoped "always" answers, compaction hooks and a summariser, a deferred tool catalog, input repair, `AGENTS.md` discovery, a system prompt built from tool guidelines, and the system delta for warm prompt caches.

### manifatura-mcp

- MCP servers' tools, over stdio or streamable HTTP.

### manifatura-models

- Llama.cpp and any other OpenAI-compatible server behind a `provider/model-id` registry.

### manifatura-store

- Sessions as JSON lines, repaired after a crash mid-write.

### manifatura-tools

- `read`, `edit` (which also creates files), `grep` and `glob` (respecting `.gitignore`), and `bash` with background jobs; `Local`; script tools.
