# Changelog

Changes to `manifatura`. It follows [Semantic Versioning](https://semver.org); before 1.0, a minor version may change the API. New entries go under `## Unreleased` as they land, in the shape [`.github/release-notes.md`](https://github.com/manifatura/manifatura/blob/main/.github/release-notes.md) gives.

Releases up to 0.13.0, when every crate was released together at one version, are in the repository's [CHANGELOG.md](https://github.com/manifatura/manifatura/blob/main/CHANGELOG.md).

## Unreleased

- `images` feature: `tools::read` shows the model an image file, `mcp` the images servers return, and `tools::image::open` readies one for a tool of your own.

## 0.14.0

#### Breaking

- Rules, approvals and durable execution are composed on `actions::Actions`: see the changelogs of `manifatura-actions`, `manifatura-policy` and `manifatura-durable`.
