# Release notes template

Each crate has its own changelog, `crates/<name>/CHANGELOG.md`. A change goes into the changelog of every crate it changes, under `## Unreleased`, as it lands, in the shape below.

At release, only the crates with entries under `## Unreleased` get a new version: a patch when nothing breaks, additions included, and a minor for a breaking change (before 1.0, Cargo takes a patch as compatible and a minor as not). The release pull request sets each one's `version`, the requirement in the workspace's `[workspace.dependencies]`, and turns its `## Unreleased` into `## <version>`. A crate whose dependency's new version it must require gets a version too, with the entry "Requires `<crate>` <version>." Before merging, run `cargo semver-checks -p <crate>` for each crate with a new version: it compares the API with the last one on crates.io and fails when the version is too small for what changed. CI runs it too. After merging, each crate is published with `cargo publish -p <crate>`, dependencies first, and tagged `<crate>-v<version>`.

```markdown
## Unreleased

#### Breaking

- `Type` is `#[non_exhaustive]`: build one with `Type::new(…)`.

#### Changes

- New, as `manifatura::<crate>` behind the `<crate>` feature (off by default): what it does.
- `Type::method`, what it is for.
```

Rules:

- `#### Breaking` comes first, and only when the crate has breaking changes; then `#### Changes`. A release with no breaking changes lists its changes straight under the version, without `#### Changes`.
- A breaking entry says what to change in code that uses it (`..` in patterns, `Type::new` in place of a literal, the new name).
- One entry per change, naming things as the code does, in backticks: types, functions, features. Say what it does for someone using the crate, not how it is built.
- A change that touches several crates is listed in each one's changelog, saying what it means for that crate. The facade, `manifatura`, lists what changes for it: its features and re-exports.
- A new crate's first entry starts `New, as manifatura::<module> behind the <feature> feature`, and says whether the feature is on by default.
