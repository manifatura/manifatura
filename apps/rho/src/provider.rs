//! The active model connection is independent of the workspace and the session's model ID.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result, ensure};
use manifatura::auth::openai::{API_BASE, SignIn};
use manifatura::providers::{ModelOverride, Models, OpenAi, responses::Responses};
use manifatura::{Abort, BoxStream, Effort, ModelInfo, ModelRequest, Provider, StreamEvent};
use serde::{Deserialize, Serialize};

pub(crate) fn chatgpt() -> SignIn {
    let name = crate::agent::AGENT_NAME;
    SignIn::new(name, SignIn::default_path(name))
}

pub(crate) fn qualified(id: &str) -> String {
    if id.is_empty() || id.contains('/') {
        id.into()
    } else {
        format!("openai/{id}")
    }
}

#[derive(Clone)]
pub(crate) struct Model {
    pub slug: String,
    pub display_name: String,
    pub context_window: Option<u32>,
    pub default_effort: Option<Effort>,
    pub efforts: Vec<(Effort, String)>,
}

impl Model {
    pub fn api(id: &str) -> Self {
        let mut model = Self::new(format!("openai/{id}"));
        if matches!(id, "gpt-5.2" | "gpt-5.1") {
            model.context_window = Some(400_000);
            model.efforts = [Effort::Low, Effort::Medium, Effort::High]
                .map(|e| (e, String::new()))
                .to_vec();
        }
        model
    }

    pub fn new(id: impl Into<String>) -> Self {
        let slug = id.into();
        Self {
            display_name: slug.clone(),
            slug,
            context_window: None,
            default_effort: None,
            efforts: vec![],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Method {
    ChatGpt,
    SavedKey,
    Environment,
    /// An OpenAI-compatible server: llama.cpp's `llama-server`, vLLM, or a hosted API.
    Server,
    Disconnected,
}

/// The name a server's models are routed under: `server/<model id>`.
pub(crate) const SERVER: &str = "server";

/// Where `llama-server` listens unless told otherwise.
pub(crate) const DEFAULT_SERVER_URL: &str = "http://localhost:8080/v1";

/// An OpenAI-compatible server: its base URL (the one `/models` and `/chat/completions` are under) and the key it
/// takes, if any.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct Server {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

impl Server {
    /// `url` as a base URL, with no trailing slash, and `key` unless it is blank.
    pub fn new(url: &str, key: Option<String>) -> Result<Self> {
        let url = url.trim().trim_end_matches('/');
        ensure!(
            url.starts_with("http://") || url.starts_with("https://"),
            "a server's URL starts with http:// or https://, such as {DEFAULT_SERVER_URL}"
        );
        let key = key.map(|k| k.trim().to_owned()).filter(|k| !k.is_empty());
        if let Some(key) = &key {
            ensure!(
                !key.chars().any(char::is_whitespace),
                "enter a key without whitespace"
            );
        }
        Ok(Self {
            url: url.to_owned(),
            key,
        })
    }

    /// The models the server lists at `/models`, each with its context window when the server says (llama.cpp
    /// does, at `/props`).
    pub async fn models(&self) -> Result<Vec<Model>> {
        let client = client();
        let get = |url: String| {
            let request = client.get(url);
            match &self.key {
                Some(key) => request.bearer_auth(key),
                None => request,
            }
        };
        let listed: serde_json::Value = get(format!("{}/models", self.url))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .with_context(|| format!("could not reach {}", self.url))?
            .json()
            .await
            .with_context(|| format!("{}/models is not a list of models", self.url))?;
        let ids: Vec<String> = listed["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["id"].as_str())
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .collect();
        ensure!(!ids.is_empty(), "{} lists no models", self.url);
        // llama.cpp says how much context it was started with (`-c`) beside its API, not in it.
        let root = self.url.strip_suffix("/v1").unwrap_or(&self.url);
        let context_window = match get(format!("{root}/props")).send().await {
            Ok(response) if response.status().is_success() => response
                .json::<serde_json::Value>()
                .await
                .ok()
                .and_then(|props| props["default_generation_settings"]["n_ctx"].as_u64())
                .and_then(|n| u32::try_from(n).ok()),
            _ => None,
        };
        Ok(ids
            .into_iter()
            .map(|id| {
                let mut model = Model::new(format!("{SERVER}/{id}"));
                // llama-server names a model by its file unless started with --alias.
                model.display_name = id
                    .rsplit('/')
                    .next()
                    .map(|name| name.strip_suffix(".gguf").unwrap_or(name))
                    .filter(|name| !name.is_empty())
                    .unwrap_or(&id)
                    .to_owned();
                model.context_window = context_window;
                model
            })
            .collect())
    }
}

fn client() -> reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            let _ = rustls::crypto::ring::default_provider().install_default();
            reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(5))
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .expect("HTTP client")
        })
        .clone()
}

#[derive(Default, Deserialize, Serialize)]
struct Saved {
    active: Option<Method>,
    key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    server: Option<Server>,
}

fn read(path: &Path) -> Result<Saved> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("reading rho's OpenAI connection"),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Saved::default()),
        Err(e) => Err(e.into()),
    }
}

fn path() -> std::path::PathBuf {
    crate::paths::config_dir().join("openai.json")
}

pub(crate) fn choose(method: Method, key: Option<String>) -> Result<()> {
    if method == Method::Environment {
        ensure!(
            std::env::var("OPENAI_API_KEY").is_ok_and(|s| !s.trim().is_empty()),
            "OPENAI_API_KEY is not set in rho's environment"
        );
    }
    save(|saved| {
        let previous = saved.active;
        saved.active = Some(method);
        if let Some(key) = key {
            ensure!(
                !key.trim().is_empty() && !key.trim().chars().any(char::is_whitespace),
                "enter a nonempty API key without whitespace"
            );
            saved.key = Some(key.trim().to_owned());
        }
        if method == Method::SavedKey {
            ensure!(saved.key.is_some(), "no saved API key; enter a key");
        }
        if method == Method::Server {
            ensure!(saved.server.is_some(), "no saved server; enter its URL");
        }
        if method == Method::Disconnected && previous == Some(Method::SavedKey) {
            saved.key = None;
        }
        Ok(())
    })
}

/// Connects to `server` from now on, keeping it for next time.
pub(crate) fn choose_server(server: Server) -> Result<()> {
    save(|saved| {
        saved.active = Some(Method::Server);
        saved.server = Some(server);
        Ok(())
    })
}

/// Changes the saved connection with `change`, under a lock, and writes it back whole.
fn save(change: impl FnOnce(&mut Saved) -> Result<()>) -> Result<()> {
    let path = path();
    ensure!(
        path.is_absolute(),
        "set HOME or XDG_CONFIG_HOME to an absolute path before saving credentials"
    );
    fs::create_dir_all(path.parent().unwrap())?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    let mut saved = read(&path)?;
    change(&mut saved)?;
    let tmp = path.with_extension(format!("{}.tmp", manifatura::SessionId::new().as_str()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| -> Result<()> {
        file.write_all(&serde_json::to_vec(&saved)?)?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

pub(crate) enum Connection {
    ChatGpt(SignIn),
    ApiKey { key: String, environment: bool },
    Server(Server),
    Disconnected,
}

impl Connection {
    pub fn load() -> Result<Self> {
        let path = path();
        let saved = if path.is_absolute() {
            read(&path)?
        } else {
            Saved::default()
        };
        let login = chatgpt();
        let env = std::env::var("OPENAI_API_KEY")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let signed_in = login.account().is_some();
        Ok(Self::resolve(saved, env, login, signed_in))
    }

    fn resolve(saved: Saved, env: Option<String>, login: SignIn, signed_in: bool) -> Self {
        // Existing ChatGPT users keep their billing source, even with a key in the environment.
        let method = saved.active.unwrap_or(if signed_in {
            Method::ChatGpt
        } else {
            Method::Environment
        });
        match method {
            Method::ChatGpt if signed_in => Self::ChatGpt(login),
            Method::Environment => env
                .map(|key| Self::ApiKey {
                    key,
                    environment: true,
                })
                .unwrap_or(Self::Disconnected),
            Method::SavedKey => saved
                .key
                .map(|key| Self::ApiKey {
                    key,
                    environment: false,
                })
                .unwrap_or(Self::Disconnected),
            Method::Server => saved.server.map_or(Self::Disconnected, Self::Server),
            _ => Self::Disconnected,
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::ChatGpt(_) => "ChatGPT plan".into(),
            Self::ApiKey {
                environment: true, ..
            } => "OpenAI API (environment)".into(),
            Self::ApiKey { .. } => "OpenAI API (saved key)".into(),
            Self::Server(server) => format!("server at {}", server.url),
            Self::Disconnected => "No provider connected · /connect".into(),
        }
    }

    /// Who the connection is with, for what the screen says on connecting.
    pub fn provider(&self) -> &'static str {
        match self {
            Self::Server(_) => "OpenAI-compatible",
            _ => "OpenAI",
        }
    }

    pub async fn models(&self) -> Result<Vec<Model>> {
        match self {
            Self::ChatGpt(login) => Ok(login
                .models()
                .await?
                .into_iter()
                .map(|m| Model {
                    slug: qualified(&m.slug),
                    display_name: m.display_name,
                    context_window: m.context_window,
                    default_effort: m.default_effort,
                    efforts: m.efforts,
                })
                .collect()),
            Self::ApiKey { key, .. } => Ok(manifatura::auth::openai::api_models(key)
                .await?
                .iter()
                .map(|id| Model::api(id))
                .collect()),
            Self::Server(server) => server.models().await,
            Self::Disconnected => {
                anyhow::bail!("no provider connected; use /connect or `rho auth login`")
            }
        }
    }

    pub fn offers(&self, catalog: &[Model], id: &str) -> bool {
        match self {
            Self::ApiKey { .. } => id
                .strip_prefix("openai/")
                .is_some_and(|m| !m.is_empty() && !m.chars().any(char::is_whitespace)),
            Self::ChatGpt(_) | Self::Server(_) => catalog.iter().any(|model| model.slug == id),
            Self::Disconnected => false,
        }
    }

    fn routes(&self, catalog: &[Model]) -> Models {
        if let Self::Server(server) = self {
            let mut provider = OpenAi::compatible(&server.url);
            if let Some(key) = &server.key {
                provider = provider.key(key);
            }
            let mut routes = Models::new().with(SERVER, provider);
            for m in catalog {
                if let Some(context_window) = m.context_window {
                    routes = routes.with_override(
                        &m.slug,
                        ModelOverride::new()
                            .context_window(context_window)
                            .max_output((context_window / 4).max(1_024)),
                    );
                }
            }
            return routes;
        }
        let provider = match self {
            Self::ChatGpt(login) => login.provider(),
            Self::ApiKey { key, .. } => Responses::new(API_BASE).key(key),
            Self::Server(_) | Self::Disconnected => return Models::new(),
        };
        let mut routes = Models::new().with("openai", provider).with_override(
            "openai",
            ModelOverride::new()
                .context_window(272_000)
                .max_output(32_000),
        );
        for m in catalog {
            if let Some(context_window) = m.context_window {
                routes = routes.with_override(
                    &m.slug,
                    ModelOverride::new()
                        .context_window(context_window)
                        .max_output(32_000),
                );
            }
        }
        routes
    }
}

/// Sessions and subagents share the selected connection; changing it doesn't reopen the workspace.
#[derive(Clone, Default)]
pub(crate) struct Router(Arc<RwLock<Routes>>);

#[derive(Default)]
struct Routes {
    models: Models,
    /// Whether the connection is a server, whose models say nothing of the efforts they take.
    server: bool,
    /// Whether an effort was chosen for the server, which is then sent to it.
    effort_chosen: bool,
}

impl Router {
    pub fn update(&self, connection: &Connection, catalog: &[Model]) {
        let mut routes = self.0.write().unwrap();
        routes.models = connection.routes(catalog);
        routes.server = matches!(connection, Connection::Server(_));
    }

    /// Whether an effort was chosen for a server: until one is, none is sent to it, since a model's template may
    /// refuse one it does not know.
    pub fn effort_chosen(&self, chosen: bool) {
        self.0.write().unwrap().effort_chosen = chosen;
    }
}

impl Provider for Router {
    fn stream(&self, mut req: ModelRequest, abort: Abort) -> BoxStream<'static, StreamEvent> {
        req.model = qualified(&req.model);
        let routes = self.0.read().unwrap();
        if routes.server && !routes.effort_chosen {
            req.reasoning = None;
        }
        routes.models.stream(req, abort)
    }

    fn model_info(&self, model: &str) -> Option<ModelInfo> {
        self.0.read().unwrap().models.model_info(&qualified(model))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_or_existing_account_wins_over_ambient_credentials() {
        let connect = |active, signed_in, env: Option<&str>| {
            Connection::resolve(
                Saved {
                    active,
                    key: Some("saved".into()),
                    server: None,
                },
                env.map(String::from),
                chatgpt(),
                signed_in,
            )
        };
        assert!(matches!(
            connect(None, true, Some("ambient")),
            Connection::ChatGpt(_)
        ));
        assert!(matches!(
            connect(None, false, Some("ambient")),
            Connection::ApiKey {
                environment: true,
                ..
            }
        ));
        assert!(
            matches!(connect(Some(Method::SavedKey), true, Some("ambient")), Connection::ApiKey { key, environment: false } if key == "saved")
        );
        assert!(matches!(
            connect(Some(Method::Environment), true, None),
            Connection::Disconnected
        ));
        assert!(matches!(
            connect(Some(Method::ChatGpt), false, Some("ambient")),
            Connection::Disconnected
        ));
    }

    #[test]
    fn a_saved_server_is_the_connection_and_old_files_still_read() {
        let old: Saved = serde_json::from_str(r#"{"active":"saved_key","key":"k"}"#).unwrap();
        assert!(old.server.is_none());
        let server = Server::new(" http://localhost:8080/v1/ ", Some(" ".into())).unwrap();
        assert_eq!(server.url, "http://localhost:8080/v1");
        assert_eq!(server.key, None, "a blank key is none");
        let saved = Saved {
            active: Some(Method::Server),
            key: None,
            server: Some(server.clone()),
        };
        let saved: Saved = serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
        assert!(matches!(
            Connection::resolve(saved, Some("ambient".into()), chatgpt(), true),
            Connection::Server(s) if s == server
        ));
        assert!(Server::new("localhost:8080", None).is_err());
    }

    #[tokio::test]
    async fn a_server_lists_its_models_with_the_context_it_was_started_with() {
        let fake = fake::serve("qwen3.5-9b", 16_384, vec![]).await;
        let server = Server::new(&fake.url, None).unwrap();
        let models = server.models().await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].slug, "server/qwen3.5-9b");
        assert_eq!(models[0].display_name, "qwen3.5-9b");
        assert_eq!(models[0].context_window, Some(16_384));
        let connection = Connection::Server(server);
        assert!(connection.offers(&models, "server/qwen3.5-9b"));
        assert!(!connection.offers(&models, "openai/gpt-5.2"));
        let info = connection
            .routes(&models)
            .model_info("server/qwen3.5-9b")
            .unwrap();
        assert_eq!((info.context_window, info.max_output), (16_384, 4_096));

        // llama-server names a model by its file unless started with --alias.
        let fake = fake::serve("/models/Qwen3.5-9B-Q4_K_M.gguf", 8_192, vec![]).await;
        let models = Server::new(&fake.url, None)
            .unwrap()
            .models()
            .await
            .unwrap();
        assert_eq!(models[0].slug, "server//models/Qwen3.5-9B-Q4_K_M.gguf");
        assert_eq!(models[0].display_name, "Qwen3.5-9B-Q4_K_M");

        let gone = Server::new("http://127.0.0.1:9/v1", None).unwrap();
        let error = format!("{:#}", gone.models().await.err().unwrap());
        assert!(
            error.contains("could not reach http://127.0.0.1:9/v1"),
            "{error}"
        );
    }
}

/// A stand-in for an OpenAI-compatible server on a local port, as `llama-server` serves: one model, its context at
/// `/props`, and chat completions streamed from a script, one reply per request.
#[cfg(test)]
pub(crate) mod fake {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A reply, as the chunks' `delta`s and the finish reason.
    pub(crate) type Reply = (Vec<serde_json::Value>, &'static str);

    pub(crate) struct Fake {
        pub url: String,
        /// The bodies of the chat requests it was sent.
        pub requests: Arc<Mutex<Vec<serde_json::Value>>>,
    }

    pub(crate) async fn serve(model: &str, context: u32, replies: Vec<Reply>) -> Fake {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let requests: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
        let replies = Arc::new(Mutex::new(std::collections::VecDeque::from(replies)));
        let (model, seen) = (model.to_owned(), requests.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let (model, seen, replies) = (model.clone(), seen.clone(), replies.clone());
                tokio::spawn(async move {
                    let (path, body) = read(&mut socket).await;
                    let (kind, out) = match path.as_str() {
                        "/v1/models" => (
                            "application/json",
                            serde_json::json!({"object": "list", "data": [{"id": model, "object": "model"}]})
                                .to_string(),
                        ),
                        "/props" => (
                            "application/json",
                            serde_json::json!({"default_generation_settings": {"n_ctx": context}})
                                .to_string(),
                        ),
                        "/v1/chat/completions" => {
                            seen.lock().unwrap().push(body);
                            let (deltas, finish) = replies
                                .lock()
                                .unwrap()
                                .pop_front()
                                .unwrap_or((vec![serde_json::json!({"content": "(no more replies)"})], "stop"));
                            let mut out = String::new();
                            for delta in deltas {
                                let chunk = serde_json::json!({"choices": [{"index": 0, "delta": delta}]});
                                out.push_str(&format!("data: {chunk}\n\n"));
                            }
                            let end = serde_json::json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish}]});
                            out.push_str(&format!("data: {end}\n\ndata: [DONE]\n\n"));
                            ("text/event-stream", out)
                        }
                        _ => ("text/plain", String::new()),
                    };
                    let status = if out.is_empty() {
                        "404 Not Found"
                    } else {
                        "200 OK"
                    };
                    let head = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        out.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(out.as_bytes()).await;
                });
            }
        });
        Fake { url, requests }
    }

    /// A request's path and its JSON body, if it has one.
    async fn read(socket: &mut tokio::net::TcpStream) -> (String, serde_json::Value) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            let n = socket.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                return (String::new(), serde_json::Value::Null);
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
        let path = head
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_owned();
        let length = head
            .lines()
            .find_map(|l| {
                let (name, value) = l.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().ok())?
            })
            .unwrap_or(0usize);
        while buf.len() < head_end + length {
            let n = socket.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let body = serde_json::from_slice(&buf[head_end..]).unwrap_or(serde_json::Value::Null);
        (path, body)
    }
}
