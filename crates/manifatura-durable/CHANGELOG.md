# Changelog

Changes to `manifatura-durable`. It follows [Semantic Versioning](https://semver.org); before 1.0, a minor version may change the API. New entries go under `## Unreleased` as they land, in the shape [`.github/release-notes.md`](https://github.com/manifatura/manifatura/blob/main/.github/release-notes.md) gives.

Releases up to 0.13.0, when every crate was released together at one version, are in the repository's [CHANGELOG.md](https://github.com/manifatura/manifatura/blob/main/CHANGELOG.md).

## Unreleased

- Fixed: an allowed wait no longer lets the call past the other gates. `Durable::gates` asks every gate again: one that refuses still does, and one that suspends for another kind waits for its own answer. Gates that wait for the same kind share one.
- Fixed: a call `on_resume` suspended no longer runs when its session resumes with the wait unanswered, in an app without gates. It suspends again with the same token.
- `CallEntry::asked`, the kinds asked for since the call last started; data kept before it still reads. A `Storage` of your own must keep it: `answer_wait` changes only the call's record, which `StorageChecks` now checks.
