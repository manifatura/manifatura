# manifatura-tools

[![crates.io](https://img.shields.io/crates/v/manifatura-tools.svg)](https://crates.io/crates/manifatura-tools)
[![docs.rs](https://img.shields.io/docsrs/manifatura-tools)](https://docs.rs/manifatura-tools)

File tools, managed shell commands (`exec_command` and `write_stdin`), and script tools for [manifatura](https://crates.io/crates/manifatura). Each uses the session's `Env`. `Local` runs tools on this machine; enable `pty` for interactive terminals.

Most programs depend on [`manifatura`](https://crates.io/crates/manifatura) instead, which re-exports this crate as `manifatura::tools` (`tools` feature, on by default).

- [API reference](https://docs.rs/manifatura-tools)
- Guide: [Tools](https://github.com/manifatura/manifatura/blob/main/docs/tools.md)
- [manifatura's README](https://github.com/manifatura/manifatura#readme)

## Licence

Licensed under the [MIT licence](LICENSE).
