# Changelog

Changes to `manifatura-providers`. It follows [Semantic Versioning](https://semver.org); before 1.0, a minor version may change the API. New entries go under `## Unreleased` as they land, in the shape [`.github/release-notes.md`](https://github.com/manifatura/manifatura/blob/main/.github/release-notes.md) gives.

Releases up to 0.13.0, when every crate was released together at one version, are in the repository's [CHANGELOG.md](https://github.com/manifatura/manifatura/blob/main/CHANGELOG.md).

## Unreleased

- Every built-in provider sends what a tool returned besides text. Anthropic, OpenAI's Responses API and Gemini 3 and later take it in the tool's result; over Chat Completions and for older Gemini models it follows the results, labelled with the call it came from.
- `ModelOverride::images`: set it when you override anything of a model its provider doesn't describe; unset, tools' images don't reach that model.
- Requires the next `manifatura-core`.

## 0.14.2

- `ReasoningReplay::AsReceived` (`replay = "as_received"` in a config): sends a model's reasoning back to an OpenAI-compatible server the way it came, as `reasoning_details` or in `reasoning_content` or `reasoning`, so the model keeps it across tool calls. The default is still to send none.
- Reasoning a server streams in `reasoning` is no longer lost when it also sends an empty `reasoning_content`.

## 0.14.1

- A provider no longer panics on a machine with no CA certificates, as in many minimal containers, even when its server is plain `http://`. It trusts Mozilla's certificates there, bundled; the system's are used wherever there are some.

## 0.14.0

- Requires `manifatura-core` 0.14.0.
