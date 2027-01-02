# Changelog

Changes to `manifatura-mcp`. It follows [Semantic Versioning](https://semver.org); before 1.0, a minor version may change the API. New entries go under `## Unreleased` as they land, in the shape [`.github/release-notes.md`](https://github.com/manifatura/manifatura/blob/main/.github/release-notes.md) gives.

Releases up to 0.13.0, when every crate was released together at one version, are in the repository's [CHANGELOG.md](https://github.com/manifatura/manifatura/blob/main/CHANGELOG.md).

## Unreleased

- `images` feature: images a server returns (PNG, JPEG, GIF or WebP) reach the model, checked and made to fit what providers take. The text says what each one is, or why it was left out. Without the feature the model only reads that there was one, as before.
- Requires the next `manifatura-core`.

## 0.14.1

- Connecting to a server at a URL no longer panics on a machine with no CA certificates: it trusts Mozilla's there, bundled. Signing in to a server with OAuth still needs the system's.

## 0.14.0

- Requires `manifatura-core` 0.14.0.
