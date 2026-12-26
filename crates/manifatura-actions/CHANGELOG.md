# Changelog

Changes to `manifatura-actions`. It follows [Semantic Versioning](https://semver.org); before 1.0, a minor version may change the API. New entries go under `## Unreleased` as they land, in the shape [`.github/release-notes.md`](https://github.com/manifatura/manifatura/blob/main/.github/release-notes.md) gives.

Releases up to 0.13.0, when every crate was released together at one version, are in the repository's [CHANGELOG.md](https://github.com/manifatura/manifatura/blob/main/CHANGELOG.md).

## 0.14.2

- `Journal::start_approved`, called as a call starts with the questions it was approved for, for a journal that keeps them. It has a default, so a journal of your own needs no change.
- An answer kept while a call waited holds for the question it was given to: its kind, scope and reason. A rule should give the same ones each time it asks the same thing.
- `Actions` is found inside a runner that wraps it and gives it from `ToolRunner::inner`.
- Requires `manifatura-core` 0.14.1.

## 0.14.1

- `Actions` doesn't ask again what its journal already has an answer to. A call approved while its turn was suspended runs when the session goes on with someone at a prompt (`.approvals(&approvals).journal(durable)`); before, the person was asked a second time. Rules are still heard, and a denial still wins.
- `Journal::answer`, for a journal that keeps such answers. It has a default, so a journal of your own needs no change.

## 0.14.0

#### Breaking

- `Actions` is composed from three choices: `authorize(rules)`, who answers (`approvals`, `on_approval` or `approver`), and `journal`. `Actions::new()` takes no journal and keeps calls in memory: write `Actions::new().journal(j)` for `Actions::new(j)`, and `Actions::new()` for `Actions::new(MemoryJournal::new())`.
- `ask`, `ask_when` and `ask_by` say what needs approval, without a callback: `Actions::new().authorize(ask(names)).on_approval(f)` for `.hooks(ask(names, f))`. The callback gets the `Request`, whose `action` is what it got before.
- `Approvals::ask_by` is gone: `Actions::new().authorize(ask_by(when, scope)).approvals(&approvals)`.
- `Authorization::Ask`, a rule's question. A rule that asks no longer waits inside its hook: every rule is heard, any denial wins, and `Actions` then asks once for each `Question::kind`. Two rules asking about one call are one question.
- A call that needs approval with nobody set to answer is suspended (`no_approver`).
- `record` is no longer public: `Actions` records each answer.

#### Changes

- `Question`, `Approver` and `Asked`, for rules that ask and for answering in a way of your own.
- `Journal::hooks`, the hooks a journal needs, which `Actions` brings with it.
- `CallKey::of(&cx)` and its text, the same each time a call starts: an idempotency key for the services a tool writes to.
