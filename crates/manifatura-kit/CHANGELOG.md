# Changelog

Changes to `manifatura-kit`. It follows [Semantic Versioning](https://semver.org); before 1.0, a minor version may change the API. New entries go under `## Unreleased` as they land, in the shape [`.github/release-notes.md`](https://github.com/manifatura/manifatura/blob/main/.github/release-notes.md) gives.

Releases up to 0.13.0, when every crate was released together at one version, are in the repository's [CHANGELOG.md](https://github.com/manifatura/manifatura/blob/main/CHANGELOG.md).

## Unreleased

- `compaction::DropResults` also drops an old result's image, even when its text is short, and the token estimate counts images in tool results.
- Requires the next `manifatura-core`.

## 0.14.0

- Requires `manifatura-actions` and `manifatura-core` 0.14.0.
