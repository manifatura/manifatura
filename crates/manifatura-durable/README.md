# manifatura-durable

[![crates.io](https://img.shields.io/crates/v/manifatura-durable.svg)](https://crates.io/crates/manifatura-durable)
[![docs.rs](https://img.shields.io/docsrs/manifatura-durable)](https://docs.rs/manifatura-durable)

Durable execution for [manifatura](https://crates.io/crates/manifatura): turns that survive a crash, calls that never run twice unasked, and approvals that outlive the process. `Durable` is a journal for `manifatura-actions`' `Actions` runner, keeping each call in `Storage`.

Most programs depend on [`manifatura`](https://crates.io/crates/manifatura) instead, which re-exports this crate as `manifatura::durable` (`durable` feature, off by default).

- **`Durable`**: the journal (`Actions::new().journal(durable.clone())`), with the app's decision for calls a crash left started, its `hooks()` that send unanswered calls back through `Actions` after a restart, and `gates(…)` for waits answered from any process.
- **`Storage`**, with `MemoryStorage` and `FileStorage` (`fsync`ed, atomic, versioned): the calls of each session's batch in flight and the waits on them, apart from the conversation in `Store`.
- **`DurableApprovals`**: approvals kept in `Storage`, answered from any process, hours later.
- **`testing::StorageChecks`** (feature `testing`): the `Storage` contract, to run against another backend.

- [API reference](https://docs.rs/manifatura-durable)
- Guide: [Durable execution](https://github.com/manifatura/manifatura/blob/main/docs/durable.md)
- [manifatura's README](https://github.com/manifatura/manifatura#readme)

## Licence

Licensed under the [MIT licence](LICENSE).
