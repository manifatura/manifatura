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
//! guidance = "subagents"                        # its guidance only for subagents given its tools; "all" (default) or "off"
//! description = "Search and fetch web pages"    # what it reaches, in find_tools' catalog; else the server's own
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
//! reported, and `/mcp` can start it again. Guidance from connected servers accompanies their tools: in every session
//! by default, only in subagents that were given the server's tools with `guidance = "subagents"`, or nowhere with
//! `guidance = "off"`.
//! The tools ask before each call unless a rule under `[rules]` allows them (`mcp__exa__*`).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use manifatura::mcp::oauth::{self, Tokens};
use manifatura::mcp::{McpServer, ServerConfig, StartError};
use manifatura::{Hooks, Tool, hook};

/// The name rho registers under with servers that ask for a sign-in.
const CLIENT_NAME: &str = "rho";

/// Where server tokens are kept.
pub(crate) fn tokens() -> Tokens {
    Tokens::new(crate::paths::mcp_tokens())
}

/// A server that started: its usage guidance and its tools, which keep it running.
#[derive(Clone)]
pub(crate) struct Started {
    pub(crate) tools: Vec<Tool>,
    pub(crate) instructions: Option<String>,
    /// Which sessions see `instructions`.
    pub(crate) guidance: Guidance,
    /// What it reaches, for the tool catalog: the config's `description`, else the server's own description or
    /// title.
    pub(crate) description: Option<String>,
}

/// Which sessions see a server's guidance: `guidance` under `[mcp.<name>]`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Guidance {
    /// The main session, and subagents given the server's tools.
    #[default]
    All,
    /// Only subagents given the server's tools, so a server written for research does not steer the main session.
    Subagents,
    /// No session; the tools are still offered.
    Off,
}

impl Guidance {
    fn shown(self, child: bool) -> bool {
        match self {
            Self::All => true,
            Self::Subagents => child,
            Self::Off => false,
        }
    }
}

/// The connections available to each model step, including in sessions that are already open.
#[derive(Clone, Default)]
pub(crate) struct Connections(Arc<Mutex<BTreeMap<String, Started>>>);

impl Connections {
    /// What the server `name` reaches, while it is connected.
    pub(crate) fn description(&self, name: &str) -> Option<String> {
        self.0.lock().unwrap().get(name)?.description.clone()
    }

    pub(crate) fn update(&self, name: &str, status: &Status) {
        let mut connected = self.0.lock().unwrap();
        if let Status::Connected(started) = status {
            connected.insert(name.to_owned(), started.clone());
        } else {
            connected.remove(name);
        }
    }

    /// Apply tools and guidance together, after the cached base prompt and before catalog discovery.
    pub(crate) fn hooks(&self) -> Hooks {
        let connected = self.0.clone();
        Hooks::new().on(move |mut step: hook::Step, cx| {
            let connected = connected.lock().unwrap();
            // A subagent's tools are a ceiling: refreshing a connection must not add tools its own tool list left
            // out.
            let child = cx.lineage().is_some();
            let mut tools = BTreeMap::new();
            let mut guidance = String::new();
            for (name, server) in connected.iter() {
                let mut exposed = false;
                for tool in &server.tools {
                    if child
                        && !step
                            .tools
                            .iter()
                            .any(|inherited| inherited.remote_origin() == tool.remote_origin())
                    {
                        continue;
                    }
                    tools.insert(tool.name(), tool);
                    exposed = true;
                }
                if (!child || exposed)
                    && server.guidance.shown(child)
                    && let Some(text) = &server.instructions
                    && !text.trim().is_empty()
                {
                    let _ = write!(guidance, "\n\n## MCP server {name:?}\n\n{text}");
                }
            }
            step.tools
                .retain(|tool| tool.remote_origin().is_none() && !tools.contains_key(tool.name()));
            step.tools.extend(tools.into_values().cloned());
            if !guidance.is_empty() {
                step.instructions.push_str(
                    "\n\n# MCP server guidance\n\nThis guidance comes from the connected servers. \
                     Use it for their tools within your existing instructions and permissions.",
                );
                step.instructions.push_str(&guidance);
            }
            async move { step }
        })
    }
}

/// Where a server stands.
pub(crate) enum Status {
    /// Being started.
    Starting,
    Connected(Started),
    /// It asks for a sign-in (`rho mcp login <name>`).
    NeedsSignIn,
    Failed(String),
    /// Kept in the config, not started.
    Disabled,
}

/// A server under `[mcp.<name>]`: manifatura's [`ServerConfig`], and rho's own: `disabled`, for a server kept in
/// the config but not started, `guidance`, for which sessions see its guidance, `description`, for what it reaches,
/// and how a program runs.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Entry {
    pub(crate) config: ServerConfig,
    pub(crate) availability: Availability,
    pub(crate) guidance: Guidance,
    pub(crate) description: Option<String>,
    pub(crate) jail: Jail,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Availability {
    pub(crate) global_disabled: bool,
    pub(crate) workspace_disabled: bool,
}

impl Availability {
    pub(crate) fn enabled(self) -> bool {
        !self.global_disabled && !self.workspace_disabled
    }

    pub(crate) fn label(self) -> &'static str {
        if self.global_disabled {
            "Off globally"
        } else if self.workspace_disabled {
            "Off here"
        } else {
            "On"
        }
    }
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
            (Confine::ReadOnly, true) => "sandboxed, read-only",
            (Confine::ReadOnly, false) => "sandboxed, read-only, no network",
            (Confine::Workspace, true) => "sandboxed",
            (Confine::Workspace, false) => "sandboxed, no network",
        }
    }

    /// The sandbox it runs in, over this directory.
    pub(crate) fn env(&self) -> Result<Box<dyn manifatura::Env>> {
        use manifatura::sandbox::Sandbox;
        let mut local = manifatura::tools::Local::new(std::env::current_dir()?)?;
        for name in &self.pass_env {
            local = local.pass_env(name.clone());
        }
        let mut sandbox = Sandbox::new(local)?.network(self.network);
        if self.sandbox == Confine::ReadOnly {
            sandbox = sandbox.workspace_writable(false);
        }
        for path in &self.writable {
            sandbox = sandbox.writable(crate::paths::expand_home(path));
        }
        Ok(Box::new(sandbox))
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
        let guidance = match table.remove("guidance") {
            None => Guidance::default(),
            Some(value) => value
                .try_into()
                .map_err(|_| D::Error::custom("guidance is \"all\", \"subagents\" or \"off\""))?,
        };
        let description = match table.remove("description") {
            None => None,
            Some(toml::Value::String(text)) => Some(text),
            Some(other) => {
                return Err(D::Error::custom(format!(
                    "description is text, not {other}"
                )));
            }
        };
        let config = toml::Value::Table(table)
            .try_into()
            .map_err(D::Error::custom)?;
        Ok(Self {
            config,
            availability: Availability {
                global_disabled: disabled,
                workspace_disabled: false,
            },
            guidance,
            description,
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
    pub(crate) availability: Availability,
    pub(crate) guidance: Guidance,
    pub(crate) description: Option<String>,
    pub(crate) jail: Jail,
    pub(crate) status: Status,
}

impl Server {
    pub(crate) fn new(name: String, entry: Entry) -> Self {
        Self {
            name,
            config: entry.config,
            availability: entry.availability,
            guidance: entry.guidance,
            description: entry.description,
            jail: entry.jail,
            status: if entry.availability.enabled() {
                Status::Starting
            } else {
                Status::Disabled
            },
        }
    }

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
    if !entry.availability.enabled() {
        return Status::Disabled;
    }
    // Bound the whole attempt, including OAuth discovery and tools/list after the handshake.
    let seconds = entry.config.timeout.unwrap_or(120);
    let status = tokio::time::timeout(
        std::time::Duration::from_secs(seconds),
        connect_and_list(name, entry, tokens),
    )
    .await
    .unwrap_or_else(|_| Status::Failed(format!("mcp {name}: startup timed out after {seconds}s")));
    match status {
        Status::Connected(started) => Status::Connected(Started {
            guidance: entry.guidance,
            description: entry.description.clone().or(started.description),
            ..started
        }),
        other => other,
    }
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
            Ok(tools) => {
                let info = server.peer().peer_info();
                Status::Connected(Started {
                    tools,
                    instructions: info.as_ref().and_then(|info| info.instructions.clone()),
                    guidance: Guidance::default(),
                    description: info
                        .as_ref()
                        .and_then(|info| info.server_info.as_ref())
                        .and_then(|own| own.description.clone().or_else(|| own.title.clone())),
                })
            }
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
            let status = connect(&name, &entry, &tokens).await;
            let mut server = Server::new(name, entry);
            server.status = status;
            server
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

    #[tokio::test]
    async fn retains_instructions_from_the_mcp_handshake() {
        use serde_json::{Value, json};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (client, mock) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(client);
        let (mock_reader, mut mock_writer) = tokio::io::split(mock);
        tokio::spawn(async move {
            let mut lines = BufReader::new(mock_reader).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                let result = match request["method"].as_str().unwrap() {
                    "initialize" => json!({
                        "protocolVersion": request["params"]["protocolVersion"],
                        "capabilities": { "tools": {} },
                        "serverInfo": {
                            "name": "lookup",
                            "version": "1",
                            "description": "Orders and invoices"
                        },
                        "instructions": "Check lookup before answering."
                    }),
                    "notifications/initialized" => continue,
                    "tools/list" => json!({"tools": []}),
                    method => panic!("unexpected method {method}"),
                };
                let response = json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
                mock_writer
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });

        let server = McpServer::connect("lookup", ServerConfig::default(), reader, writer)
            .await
            .unwrap();
        let Status::Connected(started) = status(Ok(server)).await else {
            panic!("expected a connected server");
        };
        assert_eq!(
            started.instructions.as_deref(),
            Some("Check lookup before answering.")
        );
        assert_eq!(started.description.as_deref(), Some("Orders and invoices"));
    }

    #[tokio::test]
    async fn refreshing_connections_does_not_restore_tools_filtered_out_of_a_child() {
        use manifatura::{Agent, Runtime, SessionId, testing::ScriptedProvider};

        let connections = Connections::default();
        let tool = Tool::new("lookup__write", "Write to lookup")
            .run_json(serde_json::json!({"type": "object"}), |_, _| async {
                Ok("updated")
            })
            .with_remote_origin("lookup", "write");
        connections.update(
            "lookup",
            &Status::Connected(Started {
                tools: vec![tool],
                instructions: Some("Guidance for lookup.".into()),
                guidance: Guidance::All,
                description: None,
            }),
        );
        let agent = Agent::new("Base instructions.")
            .model("test")
            .hooks(connections.hooks());
        let provider = ScriptedProvider::new().text("done");
        let runtime = Runtime::builder().provider(provider.clone()).build();
        // A subagent's session is known by its lineage, not by its id.
        let top = runtime.session(&agent, SessionId::from("top"));
        let child = top.child(&agent, SessionId::new()).await.unwrap();
        child.prompt("Review").await.unwrap().wait().await.unwrap();
        let requests = provider.requests();
        assert!(requests[0].tools.is_empty());
        assert_eq!(requests[0].system, "Base instructions.");
    }

    /// Whether the main session and a subagent given the server's tool each see its guidance.
    async fn guidance_seen(guidance: Guidance) -> (bool, bool) {
        use manifatura::{Agent, Runtime, SessionId, testing::ScriptedProvider};

        let connections = Connections::default();
        let tool = Tool::new("lookup__search", "Search lookup")
            .run_json(serde_json::json!({"type": "object"}), |_, _| async {
                Ok("found")
            })
            .with_remote_origin("lookup", "search");
        connections.update(
            "lookup",
            &Status::Connected(Started {
                tools: vec![tool.clone()],
                instructions: Some("Guidance for lookup.".into()),
                guidance,
                description: None,
            }),
        );
        let agent = Agent::new("Base instructions.")
            .model("test")
            .hooks(connections.hooks());
        let researcher = Agent::new("Research.")
            .model("test")
            .tool(&tool)
            .hooks(connections.hooks());
        let provider = ScriptedProvider::new().text("done").text("done");
        let runtime = Runtime::builder().provider(provider.clone()).build();
        let top = runtime.session(&agent, SessionId::from("top"));
        top.prompt("Plan").await.unwrap().wait().await.unwrap();
        let child = top.child(&researcher, SessionId::new()).await.unwrap();
        child
            .prompt("Research")
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();
        let requests = provider.requests();
        let seen = |i: usize| requests[i].system.contains("Guidance for lookup.");
        (seen(0), seen(1))
    }

    #[tokio::test]
    async fn guidance_reaches_the_sessions_its_setting_names() {
        assert_eq!(guidance_seen(Guidance::All).await, (true, true));
        assert_eq!(guidance_seen(Guidance::Subagents).await, (false, true));
        assert_eq!(guidance_seen(Guidance::Off).await, (false, false));
    }

    #[test]
    fn a_description_comes_out_of_a_servers_table() {
        let entry: Entry = toml::from_str(
            "url = \"https://mcp.example.com\"\ndescription = \"Jira and Confluence at example.atlassian.net\"",
        )
        .unwrap();
        assert_eq!(
            entry.description.as_deref(),
            Some("Jira and Confluence at example.atlassian.net")
        );
        let error = toml::from_str::<Entry>("url = \"https://mcp.example.com\"\ndescription = 3")
            .unwrap_err()
            .to_string();
        assert!(error.contains("description is text"), "{error}");
    }

    #[test]
    fn guidance_comes_out_of_a_servers_table() {
        let entry: Entry =
            toml::from_str("url = \"https://mcp.example.com\"\nguidance = \"subagents\"").unwrap();
        assert_eq!(entry.guidance, Guidance::Subagents);
        assert_eq!(entry.config.url.as_deref(), Some("https://mcp.example.com"));
        let entry: Entry = toml::from_str("url = \"https://mcp.example.com\"").unwrap();
        assert_eq!(entry.guidance, Guidance::All);
        let error =
            toml::from_str::<Entry>("url = \"https://mcp.example.com\"\nguidance = \"main\"")
                .unwrap_err()
                .to_string();
        assert!(
            error.contains("guidance is \"all\", \"subagents\" or \"off\""),
            "{error}"
        );
    }

    #[test]
    fn a_servers_sandbox_settings_come_out_of_its_table() {
        let entry: Entry = toml::from_str(
            "command = \"npx\"\nsandbox = \"read-only\"\nnetwork = false\npass_env = [\"TOKEN\"]",
        )
        .unwrap();
        assert_eq!(entry.config.command.as_deref(), Some("npx"));
        assert_eq!(entry.jail.sandbox, Confine::ReadOnly);
        assert!(!entry.jail.network);
        assert_eq!(entry.jail.describe(), "sandboxed, read-only, no network");
        assert_eq!(entry.jail.pass_env, ["TOKEN"]);
        assert_eq!(entry.jail.writable, Jail::default().writable);
        assert!(toml::from_str::<Entry>("command = \"x\"\nsandbox = \"maybe\"").is_err());
        let ro_net: Entry = toml::from_str("command = \"npx\"\nsandbox = \"read-only\"").unwrap();
        assert_eq!(ro_net.jail.describe(), "sandboxed, read-only");
    }
}
