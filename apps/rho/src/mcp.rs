//! MCP servers for the chat, from `[mcp]` in `config.toml`. A server is a URL (streamable HTTP) or a program
//! (stdio):
//!
//! ```toml
//! [mcp.exa]
//! url = "https://mcp.exa.ai/mcp"
//! env_headers = { x-api-key = "EXA_API_KEY" }   # optional: without a key, Exa's free rate limit
//! eager = true                                  # offer its tools directly, rather than through find_tools
//!
//! [mcp.fs]
//! command = "npx"
//! args = ["-y", "@modelcontextprotocol/server-filesystem", "."]
//! disabled = true                               # kept, not started
//! ```
//!
//! `rho mcp add`, `remove`, `enable` and `disable` write these; `rho mcp login <name>` signs in to a server that
//! asks for OAuth, its tokens kept apart from the config. Servers start while rho connects; one that does not is
//! reported, and `/mcp` can start it again. Their tools ask before each call unless a rule under `[rules]` allows
//! them (`mcp__exa__*`).

use std::sync::Arc;

mod grants;
pub(crate) use grants::Grants;

use anyhow::Result;
use manifatura::Tool;
use manifatura::mcp::oauth::{self, Tokens};
use manifatura::mcp::{McpServer, ServerConfig, StartError};

/// The name rho registers under with servers that ask for a sign-in.
const CLIENT_NAME: &str = "rho";

/// Where server tokens are kept.
pub(crate) fn tokens() -> Tokens {
    Tokens::new(crate::paths::mcp_tokens())
}

/// A server that started: its tools, which keep it running while any agent holds them.
pub(crate) struct Started {
    pub(crate) tools: Vec<Tool>,
}

/// Where a server stands.
pub(crate) enum Status {
    /// Being started.
    Starting,
    Connected(Started),
    /// It asks for a sign-in (`rho mcp login <name>`).
    NeedsSignIn,
    Failed(String),
    /// `disabled = true`: kept in the config, not started.
    Disabled,
}

/// A server under `[mcp.<name>]`: manifatura's [`ServerConfig`], and `disabled`, rho's own, for a server kept in
/// the config but not started.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Entry {
    pub(crate) config: ServerConfig,
    pub(crate) disabled: bool,
}

impl<'de> serde::Deserialize<'de> for Entry {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let mut table = toml::Table::deserialize(deserializer)?;
        let disabled = match table.remove("disabled") {
            None => false,
            Some(toml::Value::Boolean(off)) => off,
            Some(other) => {
                return Err(D::Error::custom(format!(
                    "disabled is true or false, not {other}"
                )));
            }
        };
        let config = toml::Value::Table(table)
            .try_into()
            .map_err(D::Error::custom)?;
        Ok(Self { config, disabled })
    }
}

/// A server from the config, and where it stands.
pub(crate) struct Server {
    pub(crate) name: String,
    pub(crate) config: ServerConfig,
    pub(crate) disabled: bool,
    pub(crate) status: Status,
}

impl Server {
    /// Its tools' names, when connected.
    pub(crate) fn tool_names(&self) -> Vec<String> {
        match &self.status {
            Status::Connected(started) => started
                .tools
                .iter()
                .map(|tool| tool.name().to_owned())
                .collect(),
            _ => Vec::new(),
        }
    }

    /// What it reaches: the URL, or the command line.
    pub(crate) fn target(&self) -> String {
        match (&self.config.url, &self.config.command) {
            (Some(url), _) => url.clone(),
            (None, Some(command)) => std::iter::once(command.as_str())
                .chain(self.config.args.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(" "),
            (None, None) => String::new(),
        }
    }
}

/// Starts `name`, with its tokens when it was signed in to.
pub(crate) async fn connect(name: &str, config: ServerConfig, tokens: &Tokens) -> Status {
    let opened = McpServer::start_signed_in(name, config, tokens).await;
    status(opened).await
}

async fn status(opened: Result<Arc<McpServer>, StartError>) -> Status {
    match opened {
        Ok(server) => match server.tools().await {
            Ok(tools) => Status::Connected(Started { tools }),
            Err(problem) => Status::Failed(problem),
        },
        Err(e) if e.needs_sign_in() => Status::NeedsSignIn,
        Err(e) => Status::Failed(e.to_string()),
    }
}

/// Starts every enabled server at once; each comes back with where it stands.
pub(crate) async fn start(servers: Vec<(String, Entry)>) -> Vec<Server> {
    let tokens = tokens();
    let starting = servers.into_iter().map(|(name, entry)| {
        let tokens = tokens.clone();
        async move {
            let status = if entry.disabled {
                Status::Disabled
            } else {
                connect(&name, entry.config.clone(), &tokens).await
            };
            Server {
                name,
                config: entry.config,
                disabled: entry.disabled,
                status,
            }
        }
    });
    futures_util::future::join_all(starting).await
}

/// Starts signing in to `name`: the address to open, and the sign-in to finish.
pub(crate) async fn login(name: &str, config: &ServerConfig) -> Result<oauth::Login> {
    oauth::login(name, config, &tokens(), CLIENT_NAME)
        .await
        .map_err(anyhow::Error::msg)
}

/// Whether `text` looks like the address a browser ends on after signing in, pasted.
pub(crate) fn is_callback(text: &str) -> bool {
    let text = text.trim();
    (text.starts_with("http://127.0.0.1:") || text.starts_with("http://localhost:"))
        && text.split_once('?').is_some_and(|(_, query)| {
            query.split('&').any(|field| {
                field.starts_with("code=")
                    || field.starts_with("state=")
                    || field.starts_with("error=")
            })
        })
}
