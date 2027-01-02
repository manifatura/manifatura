//! MCP servers' tools for manifatura. A server runs as a local program over stdio, or is
//! reached at a URL over streamable HTTP. Its tools become deferred tools named
//! `<server>__<tool>`, kept out of the prompt: add `kit::catalog()` and `kit::CatalogProvider`
//! so the model can find them (`find_tools`) and run them (`run_tool`), or set `eager` to offer
//! a server's tools directly.
//!
//! ```no_run
//! # async fn demo() -> Result<(), String> {
//! use manifatura_mcp::{McpServer, ServerConfig};
//!
//! // A hosted server, with its key from the environment.
//! let exa = McpServer::start("exa", ServerConfig::http("https://mcp.exa.ai/mcp")
//!     .env_header("x-api-key", "EXA_API_KEY")).await?;
//! // A local one.
//! let fs = McpServer::start("fs", ServerConfig::stdio("npx")
//!     .args(["-y", "@modelcontextprotocol/server-filesystem", "."])).await?;
//! let tools = [exa.tools().await?, fs.tools().await?].concat();
//! # Ok(()) }
//! ```
//!
//! The protocol is [`rmcp`]'s, the official Rust SDK. [`McpServer::start`] runs a local server as
//! the user, with the user's environment. [`McpServer::start_in`] runs it through an
//! [`Env`] instead, with that env's environment, so a sandbox confines it
//! as it confines commands. A server's process stops, or its HTTP session ends, when the last
//! handle is dropped.

#![warn(missing_debug_implementations, missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use manifatura_core::{
    Env, Media, Process, SpawnSpec, Tool, ToolCx, ToolHandler, ToolOutcome, ToolResult, ToolSpec,
    async_trait,
};
use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientConfig, ErrorCode, Implementation,
    ProtocolVersion,
};
use rmcp::service::{ClientInitializeError, RoleClient, RunningService};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClient, StreamableHttpClientTransportConfig,
};
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader};
use tokio::process::Command;

pub use rmcp;

#[cfg(feature = "oauth")]
#[cfg_attr(docsrs, doc(cfg(feature = "oauth")))]
pub mod oauth;
mod tls;

const START_TIMEOUT: Duration = Duration::from_secs(30);
const STDERR_LINES: usize = 20;

/// How to reach a server: a `command` to run, or a `url`. It is `Deserialize`, so it can come
/// from an app's config file:
///
/// ```toml
/// [servers.exa]
/// url = "https://mcp.exa.ai/mcp"
/// env_headers = { x-api-key = "EXA_API_KEY" }
///
/// [servers.fs]
/// command = "npx"
/// args = ["-y", "@modelcontextprotocol/server-filesystem", "."]
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// The program to run, found on `PATH` unless it is a path. Spoken to over stdio.
    pub command: Option<String>,
    /// Its arguments.
    #[serde(default)]
    pub args: Vec<String>,
    /// Added to the environment the program inherits.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// The directory the program runs in; the app's own when `None`.
    pub cwd: Option<PathBuf>,
    /// The server's streamable HTTP endpoint, instead of a `command`.
    pub url: Option<String>,
    /// Headers sent with every HTTP request.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Headers sent with every HTTP request, each set to the value of the named environment
    /// variable, so keys stay out of config files.
    #[serde(default)]
    pub env_headers: BTreeMap<String, String>,
    /// Every tool of this server should ask before each call. Read by the app, which adds
    /// the approval hook ([`McpServer::config`]); the tools themselves carry no policy.
    #[serde(default)]
    pub approve: bool,
    /// Offer the tools in the prompt instead of deferring them to the catalog.
    #[serde(default)]
    pub eager: bool,
    /// Seconds a call may take (default 120).
    pub timeout: Option<u64>,
    /// How to sign in to a server that asks for OAuth (the `oauth` feature).
    #[serde(default)]
    pub oauth: OAuthConfig,
}

/// How to sign in to a server that asks for OAuth. Most servers need none of it: the app
/// registers itself with the server's authorization server and asks for the scopes it offers.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct OAuthConfig {
    /// A client registered ahead with the authorization server, for servers that do not take
    /// registrations (`client_id` in the config).
    pub client_id: Option<String>,
    /// HTTPS URL of this application's published OAuth Client ID Metadata Document.
    pub client_metadata_url: Option<String>,
    /// The scopes to ask for; those the server advertises when empty.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// The loopback port the browser comes back to; any free port when `None`. Set it when the
    /// pre-registered client allows only one redirect address.
    pub callback_port: Option<u16>,
    /// The registered path on the loopback listener (default `/callback`).
    pub redirect_path: Option<String>,
}

/// Why a server did not start. [`needs_sign_in`](Self::needs_sign_in) tells a server that
/// asks for OAuth apart from one that failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartError {
    message: String,
    sign_in: bool,
}

impl StartError {
    fn new(message: String) -> Self {
        Self {
            message,
            sign_in: false,
        }
    }

    /// The server answered that it needs a sign-in (HTTP 401 or 403).
    pub fn needs_sign_in(&self) -> bool {
        self.sign_in
    }
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StartError {}

impl From<StartError> for String {
    fn from(e: StartError) -> Self {
        e.message
    }
}

impl ServerConfig {
    /// A server run with `command`, over stdio.
    pub fn stdio(command: impl Into<String>) -> Self {
        Self {
            command: Some(command.into()),
            ..Self::default()
        }
    }

    /// A server at `url`, over streamable HTTP.
    pub fn http(url: impl Into<String>) -> Self {
        Self {
            url: Some(url.into()),
            ..Self::default()
        }
    }

    /// Sets the program's arguments, replacing any.
    pub fn args<S: Into<String>>(mut self, args: impl IntoIterator<Item = S>) -> Self {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    /// Adds a header to every HTTP request.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    /// Adds a header set to the value of the environment variable `var`.
    pub fn env_header(mut self, name: impl Into<String>, var: impl Into<String>) -> Self {
        self.env_headers.insert(name.into(), var.into());
        self
    }

    /// Offers the tools in the prompt instead of deferring them.
    pub fn eager(mut self, eager: bool) -> Self {
        self.eager = eager;
        self
    }
}

/// A connected server.
pub struct McpServer {
    name: String,
    config: ServerConfig,
    client: RunningService<RoleClient, ClientConfig>,
    stderr: Arc<Mutex<Vec<String>>>,
    /// A server started through an env, which stops with it.
    process: Option<Mutex<Box<dyn Process>>>,
}

impl Drop for McpServer {
    fn drop(&mut self) {
        if let Some(process) = &self.process
            && let Ok(mut process) = process.lock()
        {
            process.kill();
        }
    }
}

impl std::fmt::Debug for McpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServer")
            .field("name", &self.name)
            .field("command", &self.config.command)
            .field("url", &self.config.url)
            .finish_non_exhaustive()
    }
}

fn client_config() -> ClientConfig {
    ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("manifatura", env!("CARGO_PKG_VERSION")),
    )
}

/// Installs rustls' crypto provider, which the HTTP client rmcp signs in with needs.
#[cfg(feature = "oauth")]
pub(crate) fn install_tls() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn http_client() -> reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            tls::build(|| reqwest::Client::builder().connect_timeout(Duration::from_secs(15)))
                .expect("HTTP client")
        })
        .clone()
}

impl McpServer {
    /// Starts the server, or connects to its URL, and completes the `initialize` handshake. The
    /// error says when the server needs a sign-in ([`StartError::needs_sign_in`]).
    pub async fn start(
        name: impl Into<String>,
        config: ServerConfig,
    ) -> Result<Arc<Self>, StartError> {
        Self::launch(
            name.into(),
            config,
            #[cfg(feature = "oauth")]
            None,
        )
        .await
    }

    /// Starts a local server through `env` ([`Env::spawn`]): with the env's environment and
    /// the server's own `env`, in the env's sandbox if it has one. A server reached at a URL
    /// starts as [`start`](Self::start) starts it.
    pub async fn start_in(
        name: impl Into<String>,
        config: ServerConfig,
        env: &dyn Env,
    ) -> Result<Arc<Self>, StartError> {
        let name = name.into();
        let Some(command) = config.command.clone().filter(|_| config.url.is_none()) else {
            return Self::start(name, config).await;
        };
        let mut spec = SpawnSpec::new(std::iter::once(command.clone()).chain(config.args.clone()));
        if let Some(cwd) = &config.cwd {
            spec = spec.cwd(cwd.clone());
        }
        for (key, value) in &config.env {
            spec = spec.env(key.clone(), value.clone());
        }
        let spawned = env
            .spawn(spec)
            .await
            .map_err(|e| StartError::new(format!("mcp {name}: cannot start `{command}`: {e}")))?;
        let stderr: Arc<Mutex<Vec<String>>> = Arc::default();
        let lines = stderr.clone();
        let pipe = spawned.stderr;
        tokio::spawn(async move {
            let mut pipe = BufReader::new(pipe).lines();
            while let Ok(Some(l)) = pipe.next_line().await {
                let mut lines = lines.lock().unwrap();
                if lines.len() == STDERR_LINES {
                    lines.remove(0);
                }
                lines.push(l);
            }
        });
        let mut process = spawned.process;
        let client = match handshake(
            &name,
            client_config().serve((spawned.stdout, spawned.stdin)),
            &stderr,
        )
        .await
        {
            Ok(client) => client,
            Err(error) => {
                process.kill();
                return Err(error);
            }
        };
        Ok(Arc::new(Self {
            name,
            config,
            client,
            stderr,
            process: Some(Mutex::new(process)),
        }))
    }

    /// Like [`start`](Self::start), with the tokens of a server signed in to with
    /// [`oauth::login`], from any [`oauth::TokenStore`]; a server without tokens there starts as
    /// `start` starts it.
    #[cfg(feature = "oauth")]
    #[cfg_attr(docsrs, doc(cfg(feature = "oauth")))]
    pub async fn start_signed_in<S: oauth::TokenStore + Clone + 'static>(
        name: impl Into<String>,
        config: ServerConfig,
        tokens: &S,
    ) -> Result<Arc<Self>, StartError> {
        let name = name.into();
        let manager = oauth::manager(&name, &config, tokens)
            .await
            .map_err(|e| StartError::new(e.to_string()))?;
        Self::launch(name, config, manager).await
    }

    async fn launch(
        name: String,
        config: ServerConfig,
        #[cfg(feature = "oauth")] auth: Option<rmcp::transport::auth::AuthorizationManager>,
    ) -> Result<Arc<Self>, StartError> {
        let stderr: Arc<Mutex<Vec<String>>> = Arc::default();
        let client = match (&config.command, &config.url) {
            (Some(command), None) => {
                let mut cmd = Command::new(command);
                cmd.args(&config.args).envs(&config.env);
                if let Some(d) = &config.cwd {
                    cmd.current_dir(d);
                }
                let (proc, pipe) = TokioChildProcess::builder(cmd)
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .map_err(|e| {
                        StartError::new(format!("mcp {name}: cannot start `{command}`: {e}"))
                    })?;
                if let Some(pipe) = pipe {
                    let lines = stderr.clone();
                    tokio::spawn(async move {
                        let mut pipe = BufReader::new(pipe).lines();
                        while let Ok(Some(l)) = pipe.next_line().await {
                            let mut lines = lines.lock().unwrap();
                            if lines.len() == STDERR_LINES {
                                lines.remove(0);
                            }
                            lines.push(l);
                        }
                    });
                }
                handshake(&name, client_config().serve(proc), &stderr).await?
            }
            (None, Some(url)) => {
                let headers = headers(&name, &config).map_err(StartError::new)?;
                let transport_config = StreamableHttpClientTransportConfig::with_uri(url.as_str())
                    .custom_headers(headers);
                #[cfg(feature = "oauth")]
                if let Some(manager) = auth {
                    let client = rmcp::transport::auth::AuthClient::new(http_client(), manager);
                    let client =
                        handshake(&name, http_session(client, transport_config), &stderr).await?;
                    return Ok(Arc::new(Self {
                        name,
                        config,
                        client,
                        stderr,
                        process: None,
                    }));
                }
                handshake(
                    &name,
                    http_session(http_client(), transport_config),
                    &stderr,
                )
                .await?
            }
            (Some(_), Some(_)) => {
                return Err(StartError::new(format!(
                    "mcp {name}: give a command or a url, not both"
                )));
            }
            (None, None) => {
                return Err(StartError::new(format!(
                    "mcp {name}: give a command or a url"
                )));
            }
        };
        Ok(Arc::new(Self {
            name,
            config,
            client,
            stderr,
            process: None,
        }))
    }

    /// Speaks to a server over any byte stream (a socket, or a pipe in tests).
    pub async fn connect(
        name: impl Into<String>,
        config: ServerConfig,
        reader: impl AsyncRead + Send + Unpin + 'static,
        writer: impl AsyncWrite + Send + Unpin + 'static,
    ) -> Result<Arc<Self>, String> {
        let name = name.into();
        let stderr = Arc::default();
        let client = handshake(&name, client_config().serve((reader, writer)), &stderr).await?;
        Ok(Arc::new(Self {
            name,
            config,
            client,
            stderr,
            process: None,
        }))
    }

    /// How the server was configured.
    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// The name it was started under, which prefixes its tools' names.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// `serverInfo` from the handshake (`name`, `version`).
    pub fn info(&self) -> Value {
        self.client
            .peer_info()
            .and_then(|i| serde_json::to_value(&i.server_info).ok())
            .unwrap_or(Value::Null)
    }

    /// The server's session, for requests beyond tools: resources, prompts and the rest.
    pub fn peer(&self) -> &rmcp::Peer<RoleClient> {
        self.client.peer()
    }

    fn fail(&self, what: &str) -> String {
        fail(&self.name, what, &self.stderr)
    }

    /// The server's tools, as deferred `<server>__<tool>` tools (unless `eager`).
    pub async fn tools(self: &Arc<Self>) -> Result<Vec<Tool>, String> {
        let timeout = self
            .config
            .timeout
            .map(Duration::from_secs)
            .unwrap_or(START_TIMEOUT);
        let listed = tokio::time::timeout(timeout, self.client.peer().list_all_tools())
            .await
            .map_err(|_| {
                self.fail(&format!(
                    "tools/list: no answer within {} s",
                    timeout.as_secs()
                ))
            })?
            .map_err(|e| self.fail(&format!("tools/list: {e}")))?;
        Ok(listed
            .into_iter()
            .map(|t| {
                let mut description = t.description.as_deref().unwrap_or_default().to_string();
                if description.len() > 1000 {
                    description.truncate(description.floor_char_boundary(1000));
                    description.push('…');
                }
                Tool::from_handler(
                    ToolSpec::new(
                        tool_name(&self.name, &t.name),
                        description,
                        Value::Object((*t.input_schema).clone()),
                    ),
                    Remote {
                        server: self.clone(),
                        tool: t.name.to_string(),
                    },
                )
                .with_remote_origin(&self.name, &t.name)
                .with_deferred(!self.config.eager)
            })
            .collect())
    }

    async fn call(&self, tool: &str, input: Value, cx: &ToolCx) -> ToolResult {
        let mut params = CallToolRequestParams::new(tool.to_string());
        params.arguments = match input {
            Value::Object(map) => Some(map),
            Value::Null => None,
            other => {
                return ToolResult::error(format!("{tool}: input must be an object, not {other}"));
            }
        };
        let timeout = Duration::from_secs(self.config.timeout.unwrap_or(120));
        // Dropping the call (on abort or timeout) sends `notifications/cancelled`.
        let r = tokio::select! {
            r = self.client.peer().call_tool(params) => r.map_err(|e| e.to_string()),
            _ = cx.abort().aborted() => Err("aborted".into()),
            _ = tokio::time::sleep(timeout) => Err(format!("no answer within {} s", timeout.as_secs())),
        };
        match r.and_then(|r| serde_json::to_value(r).map_err(|e| e.to_string())) {
            Ok(result) => {
                let failed = result["isError"].as_bool() == Some(true);
                // Opening images takes a while.
                let read = tokio::task::spawn_blocking(move || content(&result)).await;
                let (text, media) = match read {
                    Ok(read) => read,
                    Err(e) => return ToolResult::error(self.fail(&format!("{tool}: {e}"))),
                };
                let out = if failed {
                    ToolResult::error(text)
                } else {
                    ToolResult::ok(text)
                };
                media.into_iter().fold(out, ToolResult::with_media)
            }
            Err(e) => ToolResult::error(self.fail(&format!("{tool}: {e}"))),
        }
    }
}

/// Keep the normal handshake for existing servers. On an explicit version rejection,
/// retry once on a fresh transport with the newest mutually supported initialize revision.
#[expect(
    clippy::result_large_err,
    reason = "keep rmcp's typed initialization error for handshake, as with stdio"
)]
async fn http_session<C: StreamableHttpClient + Sync>(
    client: C,
    config: StreamableHttpClientTransportConfig,
) -> Result<RunningService<RoleClient, ClientConfig>, ClientInitializeError> {
    let transport = || StreamableHttpClientTransport::with_client(client.clone(), config.clone());
    let first = client_config();
    let requested = first.protocol_version.clone();
    let result = first.serve(transport()).await;
    if let Err(ClientInitializeError::JsonRpcError(e)) = &result
        && e.code == ErrorCode::UNSUPPORTED_PROTOCOL_VERSION
        && let Some(supported) = e.data.as_ref().and_then(|d| d["supported"].as_array())
        && let Some(version) = ProtocolVersion::KNOWN_VERSIONS.iter().rev().find(|v| {
            v.has_initialize()
                && **v != requested
                && supported.iter().any(|s| s.as_str() == Some(v.as_str()))
        })
    {
        return client_config()
            .with_protocol_version(version.clone())
            .serve(transport())
            .await;
    }
    result
}

async fn handshake(
    name: &str,
    serve: impl Future<Output = Result<RunningService<RoleClient, ClientConfig>, ClientInitializeError>>,
    stderr: &Mutex<Vec<String>>,
) -> Result<RunningService<RoleClient, ClientConfig>, StartError> {
    match tokio::time::timeout(START_TIMEOUT, serve).await {
        Ok(Ok(client)) => Ok(client),
        Ok(Err(e)) => {
            let sign_in = asks_for_sign_in(&e);
            let what = if sign_in {
                "needs a sign-in".to_owned()
            } else {
                format!("initialize: {e}")
            };
            Err(StartError {
                message: fail(name, &what, stderr),
                sign_in,
            })
        }
        Err(_) => Err(StartError::new(fail(
            name,
            "did not answer initialize within 30 s",
            stderr,
        ))),
    }
}

/// Whether the server turned the client away for want of a sign-in.
fn asks_for_sign_in(e: &ClientInitializeError) -> bool {
    use rmcp::transport::streamable_http_client::StreamableHttpError;
    if e.is_authorization_required() {
        return true;
    }
    // Without WWW-Authenticate rmcp puts the HTTP status in UnexpectedServerResponse.
    matches!(e, ClientInitializeError::TransportError { error, .. }
        if matches!(error.error.downcast_ref::<StreamableHttpError<reqwest::Error>>(),
            Some(StreamableHttpError::UnexpectedServerResponse(message)) if message.starts_with("HTTP 401 ")))
}

fn headers(
    name: &str,
    config: &ServerConfig,
) -> Result<HashMap<reqwest::header::HeaderName, reqwest::header::HeaderValue>, String> {
    let from_env = config.env_headers.iter().map(|(h, var)| {
        std::env::var(var)
            .map(|v| (h.clone(), v))
            .map_err(|_| format!("mcp {name}: environment variable {var} is not set"))
    });
    let literal = config
        .headers
        .iter()
        .map(|(h, v)| Ok((h.clone(), v.clone())));
    literal
        .chain(from_env)
        .map(|kv| {
            let (h, v) = kv?;
            let bad = |e: &dyn std::fmt::Display| format!("mcp {name}: header {h}: {e}");
            Ok((
                reqwest::header::HeaderName::try_from(h.as_str()).map_err(|e| bad(&e))?,
                reqwest::header::HeaderValue::try_from(v.as_str()).map_err(|e| bad(&e))?,
            ))
        })
        .collect()
}

fn fail(name: &str, what: &str, stderr: &Mutex<Vec<String>>) -> String {
    let stderr = stderr.lock().unwrap();
    let tail = stderr
        .iter()
        .rev()
        .take(3)
        .rev()
        .cloned()
        .collect::<Vec<_>>()
        .join(" | ");
    if tail.is_empty() {
        format!("mcp {name}: {what}")
    } else {
        format!("mcp {name}: {what} (stderr: {tail})")
    }
}

/// `<server>__<tool>`, keeping to the characters model APIs accept in tool names.
fn tool_name(server: &str, tool: &str) -> String {
    let clean = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    let mut name = format!("{}__{}", clean(server), clean(tool));
    name.truncate(64);
    name
}

/// An image of a `tools/call` result: what the text says of it, and the image when it can be
/// shown. The session sends it with each later request, so one that providers refuse would make
/// them all fail.
#[cfg(feature = "images")]
fn image(part: &Value) -> (String, Option<Media>) {
    use base64::Engine as _;
    let data = part["data"].as_str().unwrap_or_default();
    let opened = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| format!("its base64 is damaged: {e}"))
        .and_then(|bytes| manifatura_tools::image::open(&bytes));
    match opened {
        Ok(image) => (format!("[{}]", image.about), Some(image.media)),
        Err(why) => (format!("[{} left out: {why}]", marker(part)), None),
    }
}

#[cfg(not(feature = "images"))]
fn image(part: &Value) -> (String, Option<Media>) {
    (format!("[{}]", marker(part)), None)
}

/// A part that isn't text, by its type: `image image/png`.
fn marker(part: &Value) -> String {
    let kind = part["type"].as_str().unwrap_or_default();
    match part["mimeType"].as_str() {
        Some(mime) => format!("{kind} {mime}"),
        None => kind.into(),
    }
}

/// The text of a `tools/call` result, which is text parts, structured content and markers for the
/// rest, and its images.
fn content(result: &Value) -> (String, Vec<Media>) {
    let (mut parts, mut media) = (Vec::new(), Vec::new());
    for c in result["content"].as_array().into_iter().flatten() {
        match c["type"].as_str() {
            Some("text") => parts.push(c["text"].as_str().unwrap_or_default().to_string()),
            Some("resource") => {
                let r = &c["resource"];
                match r["text"].as_str() {
                    Some(t) => parts.push(t.to_string()),
                    None => parts.push(format!("[resource {}]", r["uri"].as_str().unwrap_or("?"))),
                }
            }
            Some("resource_link") => {
                parts.push(format!("[resource {}]", c["uri"].as_str().unwrap_or("?")))
            }
            Some("image") => {
                let (text, image) = image(c);
                parts.push(text);
                media.extend(image);
            }
            Some(_) => parts.push(format!("[{}]", marker(c))),
            None => {}
        }
    }
    if parts.is_empty()
        && let Some(s) = result.get("structuredContent")
    {
        return (s.to_string(), media);
    }
    if parts.is_empty() {
        return ("ok".into(), media);
    }
    (parts.join("\n"), media)
}

struct Remote {
    server: Arc<McpServer>,
    tool: String,
}

#[async_trait]
impl ToolHandler for Remote {
    async fn call(&self, input: Value, cx: ToolCx) -> ToolOutcome {
        Ok(self.server.call(&self.tool, input, &cx).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn names_and_content() {
        assert_eq!(tool_name("git hub", "list.repos"), "git_hub__list_repos");
        let r = json!({ "content": [
            { "type": "text", "text": "one" },
            { "type": "audio", "mimeType": "audio/wav", "data": "UklGRg==" },
            { "type": "resource", "resource": { "uri": "file:///a", "text": "two" } },
        ]});
        assert_eq!(content(&r).0, "one\n[audio audio/wav]\ntwo");
        assert_eq!(
            content(&json!({ "content": [], "structuredContent": { "n": 1 } })).0,
            "{\"n\":1}"
        );
    }

    #[cfg(feature = "images")]
    #[test]
    fn only_images_every_provider_takes_reach_the_model() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD;
        use image::{ImageFormat, RgbImage};
        use manifatura_core::MediaSource;

        let file = |w, h, kind| {
            let mut out = std::io::Cursor::new(Vec::new());
            RgbImage::new(w, h).write_to(&mut out, kind).unwrap();
            out.into_inner()
        };
        let part = |bytes: &[u8]| json!({ "type": "image", "mimeType": "image/png", "data": STANDARD.encode(bytes) });
        let good = file(8, 4, ImageFormat::Png);
        let (text, media) = content(&json!({ "content": [
            { "type": "text", "text": "six" },
            part(&good),
            part(&good[..good.len() / 2]),
            { "type": "image", "mimeType": "image/png", "data": "not base64!" },
            part(&file(10_000, 100, ImageFormat::Png)),
            // Says it is a PNG.
            part(&file(8, 8, ImageFormat::Gif)),
            { "type": "image", "mimeType": "image/tiff", "data": "TU0AKg==" },
        ]}));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[..2], ["six", "[PNG image, 8x4 pixels]"]);
        assert!(
            lines[2].starts_with("[image image/png left out: "),
            "{text}"
        );
        assert!(
            lines[3].starts_with("[image image/png left out: its base64 is damaged"),
            "{text}"
        );
        assert!(
            lines[4].contains("10000x100 pixels, shown at 2000x20"),
            "{text}"
        );
        assert_eq!(lines[5], "[GIF image, 8x8 pixels]");
        assert_eq!(
            lines[6],
            "[image image/tiff left out: not a PNG, JPEG, GIF or WebP image]"
        );
        assert_eq!(lines.len(), 7);

        let sizes: Vec<_> = media
            .iter()
            .map(|m| {
                assert_eq!(m.media_type, "image/png");
                let MediaSource::Base64(data) = &m.source else {
                    panic!("inline")
                };
                let bytes = STANDARD.decode(data).unwrap();
                let image = image::load_from_memory_with_format(&bytes, ImageFormat::Png).unwrap();
                (image.width(), image.height())
            })
            .collect();
        assert_eq!(sizes, [(8, 4), (2_000, 20), (8, 8)]);
    }

    #[cfg(not(feature = "images"))]
    #[test]
    fn without_the_feature_an_image_is_only_marked() {
        let r =
            json!({ "content": [{ "type": "image", "mimeType": "image/png", "data": "AAAA" }] });
        assert_eq!(content(&r), ("[image image/png]".into(), vec![]));
    }

    #[test]
    fn config_from_toml_shapes() {
        let c: ServerConfig = serde_json::from_value(json!({
            "url": "https://mcp.exa.ai/mcp", "env_headers": { "x-api-key": "EXA_API_KEY" }, "eager": true
        }))
        .unwrap();
        assert_eq!(
            c,
            ServerConfig::http("https://mcp.exa.ai/mcp")
                .env_header("x-api-key", "EXA_API_KEY")
                .eager(true)
        );
        let c: ServerConfig =
            serde_json::from_value(json!({ "command": "npx", "args": ["-y", "x"] })).unwrap();
        assert_eq!(c, ServerConfig::stdio("npx").args(["-y", "x"]));
    }

    #[tokio::test]
    async fn needs_one_transport() {
        let e = McpServer::start("x", ServerConfig::default())
            .await
            .unwrap_err();
        assert_eq!(e.to_string(), "mcp x: give a command or a url");
        assert!(!e.needs_sign_in());
        let e = McpServer::start(
            "x",
            ServerConfig::http("http://localhost:1").env_header("k", "MANIFATURA_TEST_UNSET"),
        )
        .await
        .unwrap_err();
        assert_eq!(
            e.to_string(),
            "mcp x: environment variable MANIFATURA_TEST_UNSET is not set"
        );
    }

    /// `cargo test -p manifatura-mcp -- --ignored`: Exa's hosted server, keyless.
    #[tokio::test]
    #[ignore = "network"]
    async fn exa_over_http() {
        let s = McpServer::start("exa", ServerConfig::http("https://mcp.exa.ai/mcp"))
            .await
            .unwrap();
        let tools = s.tools().await.unwrap();
        let search = tools
            .iter()
            .find(|t| t.name() == "exa__web_search_exa")
            .expect("search tool");
        let r = search
            .call(
                json!({ "query": "Rust programming language", "numResults": 1 }),
                ToolCx::detached("c"),
            )
            .await
            .unwrap();
        assert!(!r.is_error, "{}", r.output);
        assert!(r.output.to_lowercase().contains("rust"));
    }
}

#[cfg(test)]
mod protocol {
    use super::*;
    use serde_json::json;
    use tokio::io::AsyncWriteExt;

    /// A server with two tools, `echo` and `fail`, and one page cursor. A call of `die` ends it.
    async fn serve(
        reader: impl AsyncRead + Unpin,
        mut writer: impl AsyncWrite + Unpin,
        log: Arc<Mutex<Vec<Value>>>,
    ) {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            log.lock().unwrap().push(msg.clone());
            let id = msg["id"].clone();
            let result = match msg["method"].as_str().unwrap_or_default() {
                "initialize" => {
                    json!({ "protocolVersion": msg["params"]["protocolVersion"], "capabilities": { "tools": {} },
                    "serverInfo": { "name": "mock", "version": "1" } })
                }
                "tools/list" if msg["params"]["cursor"].is_null() => json!({
                    "tools": [{ "name": "echo", "description": "Echo text",
                        "inputSchema": { "type": "object", "properties": { "text": { "type": "string" } } } }],
                    "nextCursor": "p2" }),
                "tools/list" => json!({ "tools": [{ "name": "fail", "description": "Always fails",
                    "inputSchema": { "type": "object" } }] }),
                // The server exits in the middle of the call.
                "tools/call" if msg["params"]["name"] == "die" => return,
                "tools/call" if msg["params"]["name"] == "echo" => json!({
                    "content": [{ "type": "text", "text": msg["params"]["arguments"]["text"] }] }),
                "tools/call" => {
                    json!({ "content": [{ "type": "text", "text": "nope" }], "isError": true })
                }
                _ => continue,
            };
            let mut out =
                serde_json::to_vec(&json!({ "jsonrpc": "2.0", "id": id, "result": result }))
                    .unwrap();
            out.push(b'\n');
            writer.write_all(&out).await.unwrap();
        }
    }

    /// An env whose programs are the mock server above: it keeps what it was asked to run, and whether
    /// the program was stopped.
    #[derive(Default)]
    struct MockEnv {
        spawned: Mutex<Option<SpawnSpec>>,
        killed: Arc<std::sync::atomic::AtomicBool>,
    }

    struct MockProcess(Arc<std::sync::atomic::AtomicBool>);

    #[async_trait]
    impl Process for MockProcess {
        fn id(&self) -> Option<u32> {
            None
        }
        async fn wait(&mut self) -> std::io::Result<i32> {
            Ok(0)
        }
        fn kill(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl Env for MockEnv {
        fn cwd(&self) -> &std::path::Path {
            std::path::Path::new(".")
        }
        fn temp_dir(&self) -> &std::path::Path {
            std::path::Path::new(".")
        }
        fn describe(&self) -> String {
            "mock".into()
        }
        async fn exec(&self, _: manifatura_core::ExecSpec) -> std::io::Result<Box<dyn Process>> {
            Err(std::io::Error::other("no commands"))
        }
        async fn spawn(&self, spec: SpawnSpec) -> std::io::Result<manifatura_core::Spawned> {
            *self.spawned.lock().unwrap() = Some(spec);
            let (client, server) = tokio::io::duplex(1 << 16);
            let (sr, sw) = tokio::io::split(server);
            tokio::spawn(serve(sr, sw, Arc::default()));
            let (cr, cw) = tokio::io::split(client);
            Ok(manifatura_core::Spawned::new(
                cw,
                cr,
                tokio::io::empty(),
                Box::new(MockProcess(self.killed.clone())),
            ))
        }
        async fn read(&self, _: &std::path::Path) -> std::io::Result<Vec<u8>> {
            Ok(Vec::new())
        }
        async fn write(&self, _: &std::path::Path, _: &[u8]) -> std::io::Result<()> {
            Ok(())
        }
        async fn stat(
            &self,
            _: &std::path::Path,
        ) -> std::io::Result<Option<manifatura_core::Stat>> {
            Ok(None)
        }
        async fn list(
            &self,
            _: &std::path::Path,
        ) -> std::io::Result<Vec<manifatura_core::DirEntry>> {
            Ok(Vec::new())
        }
        async fn remove(&self, _: &std::path::Path, _: bool) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_local_server_starts_through_the_env_and_stops_with_its_handle() {
        let env = MockEnv::default();
        let mut config = ServerConfig::stdio("mock-server").args(["--fast"]);
        config.env.insert("TOKEN".into(), "t".into());
        let server = McpServer::start_in("demo", config, &env).await.unwrap();
        let spec = env.spawned.lock().unwrap().clone().unwrap();
        assert_eq!(spec.argv, ["mock-server", "--fast"]);
        assert_eq!(spec.env, [("TOKEN".to_string(), "t".to_string())]);
        assert_eq!(server.tools().await.unwrap().len(), 2);
        assert!(!env.killed.load(std::sync::atomic::Ordering::SeqCst));
        drop(server);
        assert!(env.killed.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn lists_and_calls_tools() {
        let (client, server) = tokio::io::duplex(1 << 16);
        let (sr, sw) = tokio::io::split(server);
        let log: Arc<Mutex<Vec<Value>>> = Arc::default();
        tokio::spawn(serve(sr, sw, log.clone()));
        let (cr, cw) = tokio::io::split(client);
        let s = McpServer::connect("demo", ServerConfig::default(), cr, cw)
            .await
            .unwrap();
        assert_eq!(s.info()["name"], "mock");
        let tools = s.tools().await.unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
        assert_eq!(names, ["demo__echo", "demo__fail"]);
        assert!(tools.iter().all(|t| t.is_deferred()));
        let r = tools[0]
            .call(json!({ "text": "hi" }), ToolCx::detached("c1"))
            .await
            .unwrap();
        assert_eq!((r.output.as_str(), r.is_error), ("hi", false));
        let r = tools[1]
            .call(json!({}), ToolCx::detached("c2"))
            .await
            .unwrap();
        assert_eq!((r.output.as_str(), r.is_error), ("nope", true));
        let methods: Vec<String> = log
            .lock()
            .unwrap()
            .iter()
            .map(|m| m["method"].as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(
            methods,
            [
                "initialize",
                "notifications/initialized",
                "tools/list",
                "tools/list",
                "tools/call",
                "tools/call"
            ]
        );
    }
    #[tokio::test]
    async fn a_server_that_exits_mid_call_gives_error_results() {
        let (client, server) = tokio::io::duplex(1 << 16);
        let (sr, sw) = tokio::io::split(server);
        tokio::spawn(serve(sr, sw, Arc::default()));
        let (cr, cw) = tokio::io::split(client);
        let s = McpServer::connect("demo", ServerConfig::default(), cr, cw)
            .await
            .unwrap();
        let tools = s.tools().await.unwrap();
        let echo = tools.iter().find(|t| t.name() == "demo__echo").unwrap();
        let r = tokio::time::timeout(
            Duration::from_secs(5),
            s.call("die", json!({}), &ToolCx::detached("c1")),
        )
        .await
        .expect("a call to a server that exited ends");
        assert!(r.is_error, "{}", r.output);
        // The next call reports the server gone, rather than hanging.
        let r = tokio::time::timeout(
            Duration::from_secs(5),
            echo.call(json!({ "text": "hi" }), ToolCx::detached("c2")),
        )
        .await
        .expect("a call after the server exited ends")
        .unwrap();
        assert!(r.is_error, "{}", r.output);
    }

    #[tokio::test]
    async fn listing_tools_times_out_when_server_stalls() {
        let (client, server) = tokio::io::duplex(1 << 16);
        let (sr, mut sw) = tokio::io::split(server);
        tokio::spawn(async move {
            let mut lines = BufReader::new(sr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).unwrap();
                if msg["method"].as_str() == Some("initialize") {
                    let mut out = serde_json::to_vec(&json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "result": {
                            "protocolVersion": msg["params"]["protocolVersion"],
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "stall", "version": "1" }
                        }
                    }))
                    .unwrap();
                    out.push(b'\n');
                    sw.write_all(&out).await.unwrap();
                }
                // Deliberately ignore `tools/list` to simulate a stalled server.
            }
        });
        let (cr, cw) = tokio::io::split(client);
        let cfg = ServerConfig {
            timeout: Some(1),
            ..Default::default()
        };
        let s = McpServer::connect("stall", cfg, cr, cw).await.unwrap();
        let err = s.tools().await.unwrap_err();
        assert!(err.contains("no answer within 1 s"), "{err}");
    }
}
