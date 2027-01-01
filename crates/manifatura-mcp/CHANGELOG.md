# Changelog

Changes to `manifatura-mcp`. It follows [Semantic Versioning](https://semver.org); before 1.0, a minor version may change the API. New entries go under `## Unreleased` as they land, in the shape [`.github/release-notes.md`](https://github.com/manifatura/manifatura/blob/main/.github/release-notes.md) gives.

Releases up to 0.13.0, when every crate was released together at one version, are in the repository's [CHANGELOG.md](https://github.com/manifatura/manifatura/blob/main/CHANGELOG.md).

## Unreleased

- Images a server returns (PNG, JPEG, GIF or WebP, up to 4.5 MB of base64) reach the model, which until now only read that there was one.
- Requires the next `manifatura-core`.

## 0.14.1

- Connecting to a server at a URL no longer panics on a machine with no CA certificates: it trusts Mozilla's there, bundled. Signing in to a server with OAuth still needs the system's.

## 0.14.0

- Requires `manifatura-core` 0.14.0.
