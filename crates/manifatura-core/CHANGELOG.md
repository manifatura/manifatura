# Changelog

Changes to `manifatura-core`. It follows [Semantic Versioning](https://semver.org); before 1.0, a minor version may change the API. New entries go under `## Unreleased` as they land, in the shape [`.github/release-notes.md`](https://github.com/manifatura/manifatura/blob/main/.github/release-notes.md) gives.

Releases up to 0.13.0, when every crate was released together at one version, are in the repository's [CHANGELOG.md](https://github.com/manifatura/manifatura/blob/main/CHANGELOG.md).

## Unreleased

- Added `Process::wait_job` so an environment can track children after the launcher exits.

## 0.14.1

- `ToolRunner::inner`, giving an `AnyRunner` (every runner is one), for a runner that wraps another, such as to trace it: `HookCx::runner` and `ToolCx::runner` find the one inside by its type. A wrapper of `Actions` that gives it no longer stops every turn.

## 0.14.0

- `ToolRunner::hooks`, the hooks a runner needs in each session that uses it, run before the runtime's and the agent's. A runner without any changes nothing.
- `HookEvent::KEEP_LAST`, for an event of your own whose hooks' answers add up: its `next` gets a copy after the last hook too. Off unless set.
