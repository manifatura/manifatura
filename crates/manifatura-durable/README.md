# manifatura-durable

Durable execution for [manifatura](https://crates.io/crates/manifatura), built strictly on `manifatura-core`'s public hooks and re-entrant turn boundaries (`Session::resume`, `hook::UnfinishedCalls`, `ToolDecision::Suspend`).

- **`Journal`** — write-ahead operational checkpoint store, kept separate from `Store` (conversation history) and keyed by `(SessionId, message_entry, last_branch)` so `Session::branch` invalidates stale checkpoints automatically and completed batches are garbage-collected after `Role::Tool` commits.
- **`MemoryJournal` and `FileJournal`** — in-memory and fsync-backed atomic file journals with zero external database dependencies.
- **`Durable`** — composable `Hooks` bundle that replays completed tool calls (including their `ToolCx::set_state` writes and custom records), guards against double-executing crashed side effects via `CrashRecovery`, and coordinates durable waits.
- **`DurableApprovals`** — process-surviving human/external approvals that suspend turns to `Journal` and resume them hours or days later from any process.
- **`testing::JournalChecks`** (feature `testing`) — executable conformance suite for custom `Journal` backends (SQLite, Postgres, Redis, etc.).
