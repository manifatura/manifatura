# Changelog

Changes to `manifatura-providers`. It follows [Semantic Versioning](https://semver.org); before 1.0, a minor version may change the API. New entries go under `## Unreleased` as they land, in the shape [`.github/release-notes.md`](https://github.com/manifatura/manifatura/blob/main/.github/release-notes.md) gives.

Releases up to 0.13.0, when every crate was released together at one version, are in the repository's [CHANGELOG.md](https://github.com/manifatura/manifatura/blob/main/CHANGELOG.md).

## Unreleased

- A provider no longer panics on a machine with no CA certificates, as in many minimal containers, even when its server is plain `http://`. It trusts Mozilla's certificates there, bundled; the system's are used wherever there are some.

## 0.14.0

- Requires `manifatura-core` 0.14.0.
