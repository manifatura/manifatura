# manifatura-actions

[![crates.io](https://img.shields.io/crates/v/manifatura-actions.svg)](https://crates.io/crates/manifatura-actions)
[![docs.rs](https://img.shields.io/docsrs/manifatura-actions)](https://docs.rs/manifatura-actions)

What a [manifatura](https://crates.io/crates/manifatura) agent does, who may allow it, and what it did. `Authorize` is the hook event asking whether an action may happen, a tool call or anything a tool finds while it runs; every hook must allow. `Actions` is the tool runner that asks it about each call, in one fixed order with a journal of the call: replay, authorize, mark started, run, record. `ask` and `Approvals` ask a person, from any client.

Most programs depend on [`manifatura`](https://crates.io/crates/manifatura) instead, which re-exports this crate as `manifatura::actions` (`actions` feature, on by default).

- [API reference](https://docs.rs/manifatura-actions)
- Guides: [Approvals](https://github.com/manifatura/manifatura/blob/main/docs/approvals.md), [hooks](https://github.com/manifatura/manifatura/blob/main/docs/hooks.md)
- [manifatura's README](https://github.com/manifatura/manifatura#readme)

## Licence

Licensed under the [MIT licence](LICENSE).
