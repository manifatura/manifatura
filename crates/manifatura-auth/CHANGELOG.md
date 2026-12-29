# Changelog

Changes to `manifatura-auth`. It follows [Semantic Versioning](https://semver.org); before 1.0, a minor version may change the API. New entries go under `## Unreleased` as they land, in the shape [`.github/release-notes.md`](https://github.com/manifatura/manifatura/blob/main/.github/release-notes.md) gives.

Releases up to 0.13.0, when every crate was released together at one version, are in the repository's [CHANGELOG.md](https://github.com/manifatura/manifatura/blob/main/CHANGELOG.md).

## 0.14.1

- Signing in to OpenAI no longer panics on a machine with no CA certificates: it trusts Mozilla's there, bundled.
- Requires `manifatura-providers` 0.14.1.

## 0.14.0

- Requires `manifatura-core` and `manifatura-providers` 0.14.0.
