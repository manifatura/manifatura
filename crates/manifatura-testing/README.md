# manifatura-testing

[![crates.io](https://img.shields.io/crates/v/manifatura-testing.svg)](https://crates.io/crates/manifatura-testing)
[![docs.rs](https://img.shields.io/docsrs/manifatura-testing)](https://docs.rs/manifatura-testing)

Test helpers for [manifatura](https://crates.io/crates/manifatura) apps, hook bundles, envs and stores: a scripted provider that can fail on purpose, a store that fails when told to, an env whose files are in memory, tools that misbehave, and conformance checks that run every promise of the `Env` and `Store` traits against an implementation.

Most programs depend on [`manifatura`](https://crates.io/crates/manifatura) instead, which re-exports this crate as `manifatura::testing` (`testing` feature).

- [API reference](https://docs.rs/manifatura-testing)
- Guides: [Environments](https://github.com/manifatura/manifatura/blob/main/docs/environments.md#testing-an-env), [Agents and sessions](https://github.com/manifatura/manifatura/blob/main/docs/sessions.md)
- [manifatura's README](https://github.com/manifatura/manifatura#readme)

## Licence

Licensed under the [MIT licence](LICENSE).
