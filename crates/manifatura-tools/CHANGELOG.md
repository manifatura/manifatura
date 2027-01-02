# Changelog

Changes to `manifatura-tools`. It follows [Semantic Versioning](https://semver.org); before 1.0, a minor version may change the API. New entries go under `## Unreleased` as they land, in the shape [`.github/release-notes.md`](https://github.com/manifatura/manifatura/blob/main/.github/release-notes.md) gives.

Releases up to 0.13.0, when every crate was released together at one version, are in the repository's [CHANGELOG.md](https://github.com/manifatura/manifatura/blob/main/CHANGELOG.md).

## Unreleased

- `images` feature: `read` shows the model a PNG, JPEG, GIF or WebP file, made smaller where providers need it and with transparent parts white. Without the feature it is a binary file, as before. `image::open` does the same for a tool of your own.
- Requires the next `manifatura-core`.

## 0.14.6

- `Exec::release` lets go of what a command left running in the background (`server &`), so that it runs on after the app exits. Without it, dropping the `Exec` still stops every command. Watchers hear of it as `ExecEvent::Released`.
- `ProcessInfo::pid`, the process ID of a command's shell.

## 0.14.5

- `grep` shows the part of a long line around the match, instead of its first 300 characters, which could leave the match out. It marks where the line was cut, and counts the line's matches that are not shown.

## 0.14.4

- Added `edit` and `write`: exact replacements in a file, and a whole file at once, for models that were not trained on `apply_patch`'s format. `by_name` accepts them; `file_tools()` is unchanged.
- `apply_patch`'s description no longer says not to wrap the patch in JSON, which was wrong with every provider but OpenAI's Responses API.
- Calls that change the same file take turns even when they come from different tools or sessions.

## 0.14.3

- `web_fetch` works on a machine with no CA certificates: it trusts Mozilla's there, bundled.

## 0.14.2

- `exec_command` returns soon after the command's shell exits, instead of waiting out `yield_time_ms`, when only what the shell started in the background is left (`server & sleep 1; check`). The result gives the session ID and the shell's exit code. A `write_stdin` poll does the same the first time.

## 0.14.1

- Keep local non-terminal background children tracked and stoppable after their launcher exits.
- Requires `manifatura-core` 0.14.2.

## 0.14.0

- Requires `manifatura-actions` and `manifatura-core` 0.14.0.
