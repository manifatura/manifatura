# Changelog

Changes to `manifatura-policy`. It follows [Semantic Versioning](https://semver.org); before 1.0, a minor version may change the API. New entries go under `## Unreleased` as they land, in the shape [`.github/release-notes.md`](https://github.com/manifatura/manifatura/blob/main/.github/release-notes.md) gives.

Releases up to 0.13.0, when every crate was released together at one version, are in the repository's [CHANGELOG.md](https://github.com/manifatura/manifatura/blob/main/CHANGELOG.md).

## 0.14.0

#### Breaking

- `Policy::hooks` takes no `Approvals`: give the policy to `Actions`, as `Actions::new().authorize(policy).approvals(&approvals)`. `Policy::hooks()` is for one agent.

#### Changes

- A policy's questions go to whoever the app's `Actions` asks, a person at a prompt or one answering days later through `manifatura-durable`, with the same rules.
- `Policy::allow`, `Policy::ask` and `Policy::deny`, rules on tool names written in code.
- `Decided`, a hook event run each time the policy decides an action, before it goes ahead, is refused or is asked about: the action, the `Verdict`, and whether an earlier "always" covers it. With no hook for it, nothing changes.
- `Policy::record_decisions(which)`, hooks that keep the decisions `which` picks as custom `policy` records in the session.
- `Verdict::resources`, each resource of the action with the rule for it: `git status && cargo test` names both rules that allow it.
