# Changelog

Changes to `manifatura-core`. It follows [Semantic Versioning](https://semver.org); before 1.0, a minor version may change the API. New entries go under `## Unreleased` as they land, in the shape [`.github/release-notes.md`](https://github.com/manifatura/manifatura/blob/main/.github/release-notes.md) gives.

Releases up to 0.13.0, when every crate was released together at one version, are in the repository's [CHANGELOG.md](https://github.com/manifatura/manifatura/blob/main/CHANGELOG.md).

## 0.14.0

- `ToolRunner::hooks`, the hooks a runner needs in each session that uses it, run before the runtime's and the agent's. A runner without any changes nothing.
- `HookEvent::KEEP_LAST`, for an event of your own whose hooks' answers add up: its `next` gets a copy after the last hook too. Off unless set.
