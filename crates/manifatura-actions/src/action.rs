//! What is asked about: [`Action`].

use manifatura_core::ToolCall;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What is asked about: a tool call, or anything an app asks to authorize, such as a
/// connection to a host. A policy decides actions, and a person approves them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Action {
    /// The tool's name, or the name an app gives the action, such as `connect`.
    pub name: String,
    /// Another name rules may use for it, such as `mcp__server__tool` for an MCP tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// Its input: a tool call's arguments, or what the app says about the action.
    #[serde(default)]
    pub input: Value,
    /// The call's id, when the action is a tool call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    /// What to show a person, when the name and input don't say it: `connect to docs.rs:443`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// What a grant for it would cover, as the code that asks proposes it, in its resources'
    /// terms (`docs.rs`); empty to leave that to the policy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<String>,
}

impl Action {
    /// The action `name`, with `input`.
    pub fn new(name: impl Into<String>, input: Value) -> Self {
        Self {
            name: name.into(),
            alias: None,
            input,
            call_id: None,
            summary: None,
            grants: Vec::new(),
        }
    }

    /// The other name rules may use for it.
    pub fn alias(mut self, alias: impl Into<String>) -> Self {
        self.alias = Some(alias.into());
        self
    }

    /// What to show a person.
    pub fn summary(mut self, summary: impl Into<String>) -> Self {
        self.summary = Some(summary.into());
        self
    }

    /// Proposes what a grant would cover: the resource patterns to keep, such as a host.
    pub fn grant<S: Into<String>>(mut self, grants: impl IntoIterator<Item = S>) -> Self {
        self.grants = grants.into_iter().map(Into::into).collect();
        self
    }

    /// Whether it is a tool call.
    pub fn is_call(&self) -> bool {
        self.call_id.is_some()
    }
}

impl From<&ToolCall> for Action {
    fn from(call: &ToolCall) -> Self {
        Self {
            call_id: Some(call.id.clone()),
            ..Self::new(call.name.clone(), call.input.clone())
        }
    }
}

impl From<ToolCall> for Action {
    fn from(call: ToolCall) -> Self {
        Self::from(&call)
    }
}
