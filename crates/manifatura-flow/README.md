# manifatura-flow

[![crates.io](https://img.shields.io/crates/v/manifatura-flow.svg)](https://crates.io/crates/manifatura-flow)
[![docs.rs](https://img.shields.io/docsrs/manifatura-flow)](https://docs.rs/manifatura-flow)

Deterministic workflow orchestration for [manifatura](https://crates.io/crates/manifatura), built strictly above `manifatura-core` (zero core changes).

Most programs depend on [`manifatura`](https://crates.io/crates/manifatura) instead, which re-exports this crate as `manifatura::flow` (`flow` feature, off by default).

- **Typed state-machine graphs (`Graph<S>`)** — Rust code controls every transition (`Next::goto`, `Next::End`), including bounded cycles (`max_transitions`).
- **Four composable node types** — deterministic Rust `node`, isolated `agent_node` (deterministic child sessions that reattach across crashes and bubble up `manifatura-durable` suspensions), human/external `wait_node`, and concurrent `parallel` fan-out/fan-in.
- **Session-tree persistence** — each step is one custom record on a coordinator `Session`, holding the transition and the fields of the state it changed, so `Session::branch()` gives step-level time-travel rewind for free and `Session::watch()` streams live progress.

- [API reference](https://docs.rs/manifatura-flow)
- Guide: [Deterministic workflows](https://github.com/onatm/manifatura/blob/main/docs/flows.md)
- [manifatura's README](https://github.com/onatm/manifatura#readme)

## Licence

Licensed under the [MIT licence](LICENSE).
