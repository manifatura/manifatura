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
//! sandbox = "workspace"                         # "workspace" (default), "read-only" or "off"
//! network = true                                # default; false keeps it to localhost
//! writable = ["~/.npm", "~/.cache"]             # where else it may write (the default shown)
//! pass_env = ["GITHUB_TOKEN"]                   # your variables it may see, beyond `env`
//! ```
//!
//! A program runs in rho's sandbox, like the commands rho runs: it writes only to the workspace, the scratch
//! directories and `writable`, and sees only an allowlist of your environment (`PATH`, `HOME`, …), its `env` and
//! `pass_env`. `sandbox = "off"` runs it as you, with your whole environment.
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

/// A server under `[mcp.<name>]`: manifatura's [`ServerConfig`], and rho's own: `disabled`, for a server kept in
/// the config but not started, and how a program runs.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Entry {
    pub(crate) config: ServerConfig,
    pub(crate) disabled: bool,
    pub(crate) jail: Jail,
}

/// How a server that is a program runs: in rho's sandbox, read-only, or as you.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Confine {
    #[default]
    Workspace,
    ReadOnly,
    Off,
}

/// What a program's sandbox allows it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Jail {
    pub(crate) sandbox: Confine,
    pub(crate) network: bool,
    pub(crate) writable: Vec<String>,
    pub(crate) pass_env: Vec<String>,
}

impl Default for Jail {
    fn default() -> Self {
        Self {
            sandbox: Confine::Workspace,
            network: true,
            // Where npx and uvx keep what they download.
            writable: vec!["~/.npm".into(), "~/.cache".into()],
            pass_env: Vec::new(),
        }
    }
}

impl Jail {
    /// How it runs, in a few words, for `/mcp` and `rho mcp get`.
    pub(crate) fn describe(&self) -> &'static str {
        match (self.sandbox, self.network) {
            (Confine::Off, _) => "unsandboxed",
            (Confine::ReadOnly, _) => "sandboxed, read-only",
            (Confine::Workspace, true) => "sandboxed",
            (Confine::Workspace, false) => "sandboxed, no network",
        }
    }

    /// The sandbox it runs in, over this directory.
    fn env(&self) -> Result<Box<dyn manifatura::Env>> {
        use manifatura::sandbox::Sandbox;
        let mut local = manifatura::tools::Local::new(std::env::current_dir()?)?;
        for name in &self.pass_env {
            local = local.pass_env(name.clone());
        }
        let sandbox = Sandbox::new(local)?;
        Ok(match self.sandbox {
            Confine::ReadOnly => Box::new(sandbox.read_only()?),
            _ => {
                let mut sandbox = sandbox.network(self.network);
                for path in &self.writable {
                    sandbox = sandbox.writable(crate::paths::expand_home(path));
                }
                Box::new(sandbox)
            }
        })
    }
}

impl<'de> serde::Deserialize<'de> for Entry {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let mut table = toml::Table::deserialize(deserializer)?;
        // rho's own keys come out before the rest becomes manifatura's ServerConfig.
        let mut own = toml::Table::new();
        for key in ["sandbox", "network", "writable", "pass_env"] {
            if let Some(value) = table.remove(key) {
                own.insert(key.into(), value);
            }
        }
        let jail: Jail = toml::Value::Table(own)
            .try_into()
            .map_err(D::Error::custom)?;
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
        Ok(Self {
            config,
            disabled,
            jail,
        })
    }
}

impl Server {
    /// How it runs: `remote` for a URL, else in which sandbox.
    pub(crate) fn runs(&self) -> &'static str {
        match self.config.url {
            Some(_) => "remote",
            None => self.jail.describe(),
        }
    }
}

/// A server from the config, and where it stands.
pub(crate) struct Server {
    pub(crate) name: String,
    pub(crate) config: ServerConfig,
    pub(crate) disabled: bool,
    pub(crate) jail: Jail,
    pub(crate) status: Status,
}

impl Server {
    /// Its tools' names, when connected.
    /// The tools it offers, while it is connected.
    pub(crate) fn tools(&self) -> &[Tool] {
        match &self.status {
            Status::Connected(started) => &started.tools,
            _ => &[],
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
/// Starts `entry`: a program in its sandbox, unless it says `sandbox = "off"`; a URL signed in with `tokens`.
pub(crate) async fn connect(name: &str, entry: &Entry, tokens: &Tokens) -> Status {
    // Bound the whole attempt, including OAuth discovery and tools/list after the handshake.
    let seconds = entry.config.timeout.unwrap_or(120);
    tokio::time::timeout(
        std::time::Duration::from_secs(seconds),
        connect_and_list(name, entry, tokens),
    )
    .await
    .unwrap_or_else(|_| Status::Failed(format!("mcp {name}: startup timed out after {seconds}s")))
}

async fn connect_and_list(name: &str, entry: &Entry, tokens: &Tokens) -> Status {
    let config = entry.config.clone();
    let program = config.command.is_some() && config.url.is_none();
    if program && entry.jail.sandbox != Confine::Off {
        let env = match entry.jail.env() {
            Ok(env) => env,
            Err(e) => {
                return Status::Failed(format!(
                    "mcp {name}: cannot sandbox it here ({e:#}); sandbox = \"off\" runs it unsandboxed"
                ));
            }
        };
        return status(McpServer::start_in(name, config, env.as_ref()).await).await;
    }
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
                connect(&name, &entry, &tokens).await
            };
            Server {
                name,
                config: entry.config,
                disabled: entry.disabled,
                jail: entry.jail,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_servers_sandbox_settings_come_out_of_its_table() {
        let entry: Entry = toml::from_str(
            "command = \"npx\"\nsandbox = \"read-only\"\nnetwork = false\npass_env = [\"TOKEN\"]",
        )
        .unwrap();
        assert_eq!(entry.config.command.as_deref(), Some("npx"));
        assert_eq!(entry.jail.sandbox, Confine::ReadOnly);
        assert!(!entry.jail.network);
        assert_eq!(entry.jail.pass_env, ["TOKEN"]);
        assert_eq!(entry.jail.writable, Jail::default().writable);
        assert!(toml::from_str::<Entry>("command = \"x\"\nsandbox = \"maybe\"").is_err());
    }
}
