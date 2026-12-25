# manifatura-durable

[![crates.io](https://img.shields.io/crates/v/manifatura-durable.svg)](https://crates.io/crates/manifatura-durable)
[![docs.rs](https://img.shields.io/docsrs/manifatura-durable)](https://docs.rs/manifatura-durable)

Durable execution for [manifatura](https://crates.io/crates/manifatura): turns that survive a crash, calls that never run twice unasked, and approvals that outlive the process. `Durable` is a journal for `manifatura-actions`' `Actions` runner, keeping each call in `Storage`.

Most programs depend on [`manifatura`](https://crates.io/crates/manifatura) instead, which re-exports this crate as `manifatura::durable` (`durable` feature, off by default).

- **`Durable`**: added to an app's `Actions` with `.durable(durable)`. It keeps each call, and suspends the turn on what the rules ask until someone answers, from any process.
- **`Recovery`**: what happens to a call a crash cut short: run again, reconciled with the system it wrote to, or left waiting for a person.
- **`Storage`**, with `MemoryStorage` and `FileStorage` (`fsync`ed, atomic, versioned): the calls of each session's batch in flight and the waits on them, apart from the conversation in `Store`.
- **`DurableApprovals`**: approvals kept in `Storage`, answered from any process, hours later.
- **`testing::StorageChecks`** (feature `testing`): the `Storage` contract, to run against another backend.

- [API reference](https://docs.rs/manifatura-durable)
- Guide: [Durable execution](https://github.com/manifatura/manifatura/blob/main/docs/durable.md)
- [manifatura's README](https://github.com/manifatura/manifatura#readme)

## Licence

Licensed under the [MIT licence](LICENSE).
