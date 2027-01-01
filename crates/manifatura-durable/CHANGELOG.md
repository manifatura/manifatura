# Changelog

Changes to `manifatura-durable`. It follows [Semantic Versioning](https://semver.org); before 1.0, a minor version may change the API. New entries go under `## Unreleased` as they land, in the shape [`.github/release-notes.md`](https://github.com/manifatura/manifatura/blob/main/.github/release-notes.md) gives.

Releases up to 0.13.0, when every crate was released together at one version, are in the repository's [CHANGELOG.md](https://github.com/manifatura/manifatura/blob/main/CHANGELOG.md).

## Unreleased

- A journaled result keeps the media a tool returned. Data kept by earlier versions still reads.
- Requires the next `manifatura-core`.

## 0.14.2

- Fixed: allowing a call a crash interrupted no longer covers rules added since it started. It covers what the call was approved for then, live approvals included; anything else is asked about.
- Fixed: an answer to a waiting call no longer covers a rule added while it waited that asks for the same kind of approval.
- `CallEntry::shown` and `approved`, and `ShownQuestion`: what was asked, and what the call was approved for when it started. A `Storage` of your own must keep them, which `StorageChecks` checks. Data kept by 0.14.1 still reads; it doesn't say what was asked, so a call in flight then is asked about once more.
- `Recovery::on_version_change(VersionChange::Recover)`: a call that finished under another `version` is decided as one cut short, instead of replayed. Replaying stays the default. Until now `version` had no effect with a `Recovery`.
- Requires `manifatura-actions` 0.14.2 and `manifatura-core` 0.14.1.

## 0.14.1

- `DurableApprovals::allow_always`, `allow_and_remember` and `allow_and_remember_in`: an answer from any process can hold for the session or keep a grant, as one at a prompt can. It covers what the wait showed: if the rules changed while the call waited, it allows that call only.
- A wait's `data` shows its `scope`, `grants` and `places`.
- `WaitDecision::AllowAlways` and `AllowAndRemember`, and `CallEntry::answers`, the answers to the kinds asked for before the last. Data kept by 0.14.0 still reads; 0.14.0 can't read a call answered in one of the new ways. A `Storage` of your own must keep `answers`, which `StorageChecks` checks.
- With `Actions::journal` alone, an answer kept here holds, whoever answers now.
- Requires `manifatura-actions` 0.14.1.

## 0.14.0

#### Breaking

- `Durable::gates`, `Gate`, `GateDecision` and `DurableApprovals::gate_by` are gone. The app's rules ask, whichever way they are answered: `Actions::new().authorize(rules).durable(durable)`, with `DurableActions` in scope. A gate that suspended for a kind of its own is an `Authorize` hook answering `Authorization::ask(Question::new(request).kind(kind))`.
- What a running tool asks to authorize goes through the same rules. One that asks is refused, since a tool can't wait; before, gates weren't asked and the action was allowed.
- Resuming a session with no messages stops the turn (`no_history`), as when its `Store` was in memory. It used to call the model with an empty conversation.

#### Changes

- `DurableActions::durable`, which makes `Durable` both the journal and the approver of an `Actions`. `Durable::hooks` comes with it, and with `Actions::journal`: registering it is no longer needed, and does no harm.
- `Recovery`, what happens to calls a crash cut short: `retry`, `max_starts` and `reconcile`; anything else waits for a person. `Durable::new` still takes a function for any other decision.
- `Durable::from(storage)`, `Durable::version`, `Durable::recovery`, `Durable::approvals` and `Resume::suspend`.
- Fixed: an allowed wait no longer lets the call past the other rules. Every rule is heard again: one that refuses still does, and one that asks for another kind waits for its own answer.
- Fixed: a call `on_resume` suspended no longer runs when its session resumes with the wait unanswered. It suspends again with the same token.
- `CallEntry::asked`, the kinds asked for since the call last started; data kept before it still reads. A `Storage` of your own must keep it: `answer_wait` changes only the call's record, which `StorageChecks` now checks.
