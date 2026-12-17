//! manifatura: a small library for building agents into your own programs: a loop, typed hooks,
//! and sessions kept as a tree.
//!
//! Guides: <https://manifatura.dev>.
//!
//! The foundation (agent loop, typed hooks, sessions, tools, records) is re-exported at the root.
//! Building blocks sit behind cargo features:
//!
//! | Feature | Module |
//! | --- | --- |
//! | `actions` (default) | [`actions`]: authorizing actions, approvals, and [`actions::Actions`], the tool runner that asks about each call and keeps a journal of it |
//! | `kit` (default) | [`kit`]: hook bundles (compaction, catalog, input repair, system delta), session titles, the `task` tool for subagents, and agents written as Markdown |
//! | `providers-openai` (default) | [`providers`]: OpenAI, OpenRouter, llama.cpp and other OpenAI-compatible servers (Chat Completions) |
//! | `providers-responses` | [`providers::responses`]: OpenAI's Responses API, with pluggable credentials |
//! | `providers-anthropic` | [`providers::anthropic`]: Anthropic's Messages API, with prompt caching |
//! | `providers-vertex` | `providers::Vertex`: Gemini on Google Vertex AI |
//! | `providers-gemini` | `providers::Gemini`: Gemini Developer API (AI Studio) |
//! | `auth-google` | `auth::google::ApplicationDefault`: Google Cloud credentials for Vertex |
//! | `store-jsonl` (default) | [`store`] |
//! | `tools` (default) | [`tools`]: file tools, managed shell commands and [`tools::Local`], the env on this machine |
//! | `skills` (default) | [`skills`]: [Agent Skills](https://agentskills.io), a catalog for the prompt and a `skill` tool |
//! | `mcp` | [`mcp`]: MCP servers' tools, over stdio or HTTP |
//! | `pty` | Terminal support for [`tools::Local`]. [`tools::exec`] runs commands without a terminal with just `tools`. |
//! | `fetch` | `web_fetch` in [`tools::fetch`]: a web page as Markdown, asking before it follows a redirect to another host. |
//! | `mcp-oauth` | `mcp::oauth`: signing in to MCP servers that ask for OAuth |
//! | `policy` | [`policy`]: allow, ask and deny rules for actions and the resources they act on (commands, paths, hosts), asking through [`actions::Approvals`] |
//! | `snapshots` | [`snapshots`]: the files as each turn found them, in a git repository of their own, to restore later |
//! | `durable` | [`durable`]: crash-resumable turns, write-ahead tool journaling, idempotency policies and process-surviving approvals |
//! | `flow` | [`flow`]: deterministic typed state-machine workflows with agent steps, parallel branches, wait gates and session-tree rewind |
//! | `otel` | [`otel`]: OpenTelemetry GenAI spans and optional metrics built on hooks, with automatic parent-child lineage linking |
//! | `sandbox` | [`sandbox`]: an env whose commands run in a sandbox (macOS Seatbelt, Linux bubblewrap), writing only to the workspace, without the network |
//! | `auth` | [`auth`]: signing in to a model vendor, such as OpenAI's Sign in with ChatGPT for the user's plan |
//! | `testing` | [`testing`]: a scripted provider, a failing store, an in-memory env, and conformance checks for envs, stores, runners and (with `actions`) journals |
//!
//! [`prelude`] holds the names most programs use, following the features.

#![warn(missing_debug_implementations, missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

pub use manifatura_core::*;

#[cfg(feature = "actions")]
pub use manifatura_actions as actions;

#[cfg(feature = "kit")]
pub use manifatura_kit as kit;

#[cfg(any(
    feature = "providers-openai",
    feature = "providers-responses",
    feature = "providers-anthropic",
    feature = "providers-vertex",
    feature = "providers-gemini"
))]
pub use manifatura_providers as providers;

#[cfg(feature = "store-jsonl")]
pub use manifatura_store as store;

#[cfg(feature = "tools")]
pub use manifatura_tools as tools;

#[cfg(feature = "mcp")]
pub use manifatura_mcp as mcp;

#[cfg(feature = "skills")]
pub use manifatura_skills as skills;

#[cfg(feature = "auth")]
pub use manifatura_auth as auth;

#[cfg(feature = "testing")]
pub use manifatura_testing as testing;

#[cfg(feature = "sandbox")]
pub use manifatura_sandbox as sandbox;

#[cfg(feature = "policy")]
pub use manifatura_policy as policy;

#[cfg(feature = "snapshots")]
pub use manifatura_snapshots as snapshots;

#[cfg(feature = "durable")]
pub use manifatura_durable as durable;

#[cfg(feature = "flow")]
pub use manifatura_flow as flow;

#[cfg(feature = "otel")]
pub use manifatura_otel as otel;

pub use schemars;
pub use serde_json;

/// The names most programs use, in one import: `use manifatura::prelude::*;`. What it brings in
/// follows the features: with `skills`, [`SystemPromptExt`](skills::SystemPromptExt) gives
/// `SystemPrompt` its `skills` method.
pub mod prelude {
    pub use manifatura_core::{
        Agent, Env, Event, Hooks, Message, Runtime, Session, SessionId, Tool, ToolCx, ToolError,
        ToolFailure, ToolResult, hook,
    };

    #[cfg(feature = "kit")]
    pub use manifatura_kit::context::{ContextFiles, SystemPrompt};

    #[cfg(feature = "skills")]
    pub use manifatura_skills::{SkillSet, Skills, SystemPromptExt};
}
