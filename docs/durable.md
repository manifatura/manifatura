# Durable execution

`manifatura-durable` makes turns survive crashes and long waits (hours or days for human approval) without changing `Store`'s append-only conversation contract or adding durability opinions to `manifatura-core`.

Enable it with the `durable` feature on `manifatura`, or depend on `manifatura-durable` directly.

## Two stores, two jobs

- **`Store` (in `manifatura-core`)** holds committed conversation history as an append-only tree.
- **`Journal` (in `manifatura-durable`)** holds ephemeral in-flight execution state: write-ahead `Started` markers, per-call `Completed` checkpoints (including tool `state_writes` and `custom` records), and indexed pending waits (`PendingWait`).

Checkpoints are keyed by `BatchKey { session, message_entry, last_branch }`:
- If a user rewinds with `Session::branch()`, `last_branch` changes so stale checkpoints are ignored automatically.
- Once `Role::Tool` commits to `Store`, `Durable` deletes that batch's journal entries (`clear_batch`).

Two backends ship built-in: `MemoryJournal` (for tests and single-process apps) and `FileJournal` (atomic temp-file + `sync_all()` writes per active session). External backends (SQLite, Postgres, Redis) implement `Journal` and can verify their contract with `manifatura_durable::testing::JournalChecks` (behind the `testing` feature).

## Wiring `Durable` and `DurableApprovals`

```rust
use std::sync::Arc;
use manifatura::{Agent, Runtime, SessionId, TurnOutcome};
use manifatura::durable::{CrashRecovery, Durable, DurableApprovals, FileJournal};

let journal = Arc::new(FileJournal::open("./journal")?);
let approvals = DurableApprovals::new(journal.clone());

let durable = Durable::new(journal)
    .idempotent_tools(["read", "grep", "glob"])
    .on_crash(|call| CrashRecovery::Deny(format!("`{}` was interrupted", call.name)))
    .gate(approvals.gate_by(|call| call.name == "exec_command", "approval"));

let agent = Agent::new("Be helpful.").hooks(durable.hooks());
let session = rt.session(&agent, SessionId::from("job-1"));

match session.prompt("Run tests").await?.wait().await? {
    TurnOutcome::Replied(reply) => println!("{reply}"),
    TurnOutcome::Suspended(s) => {
        // Process can exit now. Later, another process answers the wait and resumes:
        let token = s.data["token"].as_str().unwrap();
        let wait = approvals.allow(token).await?;
        let resumed = rt.session(&agent, wait.session);
        let outcome = resumed.resume().await?.wait().await?;
        println!("{outcome}");
    }
}
```

## Composing with `manifatura-policy` and `actions::Approvals`

When using interactive policy rules alongside `Durable` (for example, in a TUI like `rho`), wrap the policy hooks with `durable.wrap(...)` instead of calling `durable.hooks()`:

```rust
let agent = Agent::new("Be helpful.")
    .hooks(durable.wrap(policy.tool_calls(&approvals)));
```

`wrap` puts `Durable`'s replay/recovery stage **before** `policy` (so already-completed calls replay without re-prompting) and its write-ahead `Started` marker **after** `policy` (so exiting while an interactive approval modal is open never leaves a false crash marker in the `Journal`).

## Crash recovery semantics

| State in `Journal` on resume | Behavior |
| --- | --- |
| `Completed` | Replays the tool's `ToolResult`, `state_writes`, and `custom` records via `ToolDecision::Result` without running the tool again. |
| `Denied` | Replays `ToolDecision::Deny` without running the tool. |
| `Waiting` | Re-suspends with the same wait token (idempotent; no duplicate prompts). |
| `Answered` | Runs (`Allow`), denies (`Deny`), or supplies the synthetic result (`Result`). |
| `Started` (crashed mid-call) | Retries if listed in `idempotent_tools`, otherwise calls `on_crash` (default: suspends as `"durable.interrupted"` so side effects are never silently double-executed). |
| Unseen (`None`) | Evaluates configured `Gate`s; writes `Waiting` and suspends, or writes `Started` before running. |
