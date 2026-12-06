# manifatura

manifatura is a small Rust library for building agents into your own programs: a loop, typed hooks, and sessions kept as a tree. The app brings the model, the UI and the policy; manifatura runs the loop between them. rho (`apps/rho`) is a coding agent built on it, and shows what the library can do.

- `manifatura-core` is the core: the loop, hooks, sessions. It holds no opinions; the loop decides nothing a hook could decide.
- The other crates are building blocks an app composes: `kit` (approvals, compaction, catalog, context, and subagents in `kit::task` and `kit::agents`), `policy`, `tools`, `sandbox`, `skills`, `mcp`, `store`, `snapshots`, `providers`, `auth`. `manifatura` is the facade.
- A feature an app needs goes in as a mechanism in the crate it belongs to, and the app decides how to use it. rho composes those mechanisms. It doesn't reimplement them, and the framework doesn't take on rho's opinions.
- Keep the API small, ergonomic and composable. A new mechanism should make sense to an app that knows nothing about rho.
- An agent may do what its tools, its env and allow/ask/deny rules permit; there is no "read-only" mode. Rules are not a security boundary; the sandbox is.
- App data rides on sessions as custom records, not new fields on tools or messages.
- Docs for each block are in `docs/`.
