# manifatura-policy

[![crates.io](https://img.shields.io/crates/v/manifatura-policy.svg)](https://crates.io/crates/manifatura-policy)
[![docs.rs](https://img.shields.io/docsrs/manifatura-policy)](https://docs.rs/manifatura-policy)

Approval policy for [manifatura](https://crates.io/crates/manifatura): rules that allow, ask about or deny actions, tool calls or anything an app asks to authorize, by name and by the resources they act on: the commands of a shell line (`exec_command(git commit)`, split with tree-sitter-bash), a path (`edit(src/**)`), a host (`web_fetch(*.github.com)`), or resources the app defines. `Actions::authorize(policy)` puts it to work: whoever the app's `Actions` asks answers its questions, and "allow and remember" turns an answer into a grant.

Most programs depend on [`manifatura`](https://crates.io/crates/manifatura) instead, which re-exports this crate as `manifatura::policy` (`policy` feature, off by default).

- [API reference](https://docs.rs/manifatura-policy)
- Guide: [Approvals](https://github.com/manifatura/manifatura/blob/main/docs/approvals.md)
- [manifatura's README](https://github.com/manifatura/manifatura#readme)

## Licence

Licensed under the [MIT licence](LICENSE).
