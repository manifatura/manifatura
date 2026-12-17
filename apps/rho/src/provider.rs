//! The providers rho is connected to, all at once: OpenAI (a ChatGPT plan or an API key), Anthropic, OpenRouter and
//! an OpenAI-compatible server. Their models share one registry, as `<provider>/<model id>`, and connecting or
//! disconnecting one changes it while sessions run. What is connected lives in `connections.json` in rho's config
//! directory, owner-only; a provider it says nothing of is reached through its key in the environment, and OpenAI
//! through the ChatGPT plan when rho is signed in to one.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use manifatura::auth::google::ApplicationDefault;
use manifatura::auth::openai::{API_BASE, SignIn};
use manifatura::providers::responses::{ReasoningSummary, Responses};
use manifatura::providers::{Anthropic, Gemini, ModelOverride, Models, OpenAi, Vertex};
use manifatura::{Effort, ModelInfo, Provider};
use serde::{Deserialize, Serialize};

/// How long to wait for a provider's connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long to wait between parts of a reply: a model can think for minutes before it writes.
const READ_TIMEOUT: Duration = Duration::from_secs(180);

pub(crate) fn chatgpt() -> SignIn {
    let name = crate::agent::AGENT_NAME;
    SignIn::new(name, SignIn::default_path(name))
}

/// A model id with its provider: a bare id is OpenAI's.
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
    /// The effort the model reasons at when none is sent, where its provider says.
    pub default_effort: Option<Effort>,
    pub efforts: Vec<(Effort, String)>,
    /// Whether the model accepts image inputs (`ModelInfo::images`).
    pub images: bool,
    /// Whether the model supports structured JSON Schema outputs (`ModelInfo::structured_output`).
    pub structured_output: bool,
}

impl Model {
    pub fn api(id: &str) -> Self {
        let mut model = Self::new(format!("openai/{id}"));
        model.images = true;
        model.structured_output = true;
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
            images: false,
            structured_output: false,
        }
    }

    /// A model `kind` listed, with the efforts it takes.
    fn listed(kind: Kind, info: ModelInfo) -> Self {
        let mut model = Self::new(format!("{}/{}", kind.name(), info.id));
        model.display_name = info.name.clone();
        model.context_window = info.context_window;
        model.images = info.images;
        model.structured_output = info.structured_output;
        model.efforts = info
            .reasoning
            .levels()
            .iter()
            .map(|e| (*e, String::new()))
            .collect();
        model
    }
}

/// A provider rho can connect to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Kind {
    OpenAi,
    Anthropic,
    OpenRouter,
    /// An OpenAI-compatible server: llama.cpp's `llama-server`, vLLM, or a hosted API.
    Server,
    Vertex,
    Gemini,
}

impl Kind {
    /// In the order `/connect` lists them.
    pub const ALL: [Kind; 6] = [
        Kind::OpenAi,
        Kind::Anthropic,
        Kind::OpenRouter,
        Kind::Server,
        Kind::Vertex,
        Kind::Gemini,
    ];

    /// What its models are named under: `<name>/<model id>`.
    pub fn name(self) -> &'static str {
        match self {
            Kind::OpenAi => "openai",
            Kind::Anthropic => "anthropic",
            Kind::OpenRouter => "openrouter",
            Kind::Server => "server",
            Kind::Vertex => "google-vertex",
            Kind::Gemini => "google",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Kind::OpenAi => "OpenAI",
            Kind::Anthropic => "Anthropic",
            Kind::OpenRouter => "OpenRouter",
            Kind::Server => "OpenAI-compatible server",
            Kind::Vertex => "Google Vertex AI",
            Kind::Gemini => "Google Gemini (AI Studio)",
        }
    }

    /// The environment variable its key is read from.
    pub fn env(self) -> Option<&'static str> {
        match self {
            Kind::OpenAi => Some("OPENAI_API_KEY"),
            Kind::Anthropic => Some("ANTHROPIC_API_KEY"),
            Kind::OpenRouter => Some("OPENROUTER_API_KEY"),
            Kind::Server => None,
            Kind::Vertex => Some("GOOGLE_CLOUD_API_KEY"),
            Kind::Gemini => Some("GEMINI_API_KEY"),
        }
    }

    /// Where its keys are made.
    pub fn keys_at(self) -> &'static str {
        match self {
            Kind::OpenAi => "platform.openai.com/api-keys",
            Kind::Anthropic => "console.anthropic.com/settings/keys",
            Kind::OpenRouter => "openrouter.ai/settings/keys",
            Kind::Server => "the server's own settings",
            Kind::Vertex => "Vertex AI express mode",
            Kind::Gemini => "Google AI Studio",
        }
    }
}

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
}

/// How a provider is reached, as `connections.json` keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub(crate) enum Access {
    /// Google supplies the credentials; only the target is saved.
    Adc { project: String, location: String },
    /// OpenAI's only: the ChatGPT plan rho is signed in to.
    ChatGpt,
    /// A key rho keeps.
    Key { key: String },
    /// The key in the provider's environment variable.
    Environment,
    /// The server's, at its URL.
    Server(Server),
    /// Not connected, even with a key in the environment.
    Off,
}

type Saved = BTreeMap<String, Access>;

fn read(path: &Path) -> Result<Saved> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Saved::default()),
        Err(e) => Err(e.into()),
    }
}

fn path() -> std::path::PathBuf {
    crate::paths::config_dir().join("connections.json")
}

fn env_key(kind: Kind) -> Option<String> {
    kind.env()
        .and_then(|var| std::env::var(var).ok())
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty())
}

/// Both Google APIs take the model ID as a single URL path segment.
pub(crate) fn gemini_id(id: &str) -> bool {
    id.strip_prefix("gemini-").is_some_and(|name| {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
    })
}

pub(crate) fn vertex_target() -> (String, String) {
    let get = |name| {
        std::env::var(name)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    (
        get("GOOGLE_CLOUD_PROJECT")
            .or_else(|| get("GCLOUD_PROJECT"))
            .unwrap_or_default(),
        get("GOOGLE_CLOUD_LOCATION").unwrap_or_default(),
    )
}

fn adc(project: &str, location: &str) -> Result<Vertex> {
    Vertex::project(project, location, ApplicationDefault::default())
        .map_err(|e| anyhow::anyhow!(e.message))
}

/// Connects `kind` through `access` from now on, keeping it for next time.
pub(crate) fn connect(kind: Kind, access: Access) -> Result<()> {
    let access = match access {
        Access::Adc { project, location } => {
            ensure!(kind == Kind::Vertex, "ADC is only for Google Vertex AI");
            adc(&project, &location)?;
            Access::Adc { project, location }
        }
        Access::Key { key } => {
            let key = key.trim().to_owned();
            ensure!(
                !key.is_empty() && !key.chars().any(char::is_whitespace),
                "enter a nonempty API key without whitespace"
            );
            Access::Key { key }
        }
        Access::Environment => {
            let var = kind.env().unwrap_or_default();
            ensure!(
                env_key(kind).is_some(),
                "{var} is not set in rho's environment"
            );
            Access::Environment
        }
        Access::ChatGpt => {
            ensure!(
                kind == Kind::OpenAi,
                "only OpenAI is reached through a ChatGPT plan"
            );
            Access::ChatGpt
        }
        other => other,
    };
    save(|saved| {
        saved.insert(kind.name().into(), access);
        Ok(())
    })
}

/// Disconnects `kind`, forgetting its key, until it is connected again.
pub(crate) fn disconnect(kind: Kind) -> Result<()> {
    save(|saved| {
        saved.insert(kind.name().into(), Access::Off);
        Ok(())
    })
}

/// Changes the saved connections with `change`, under a lock, and writes them back whole.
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
        file.write_all(&serde_json::to_vec_pretty(&saved)?)?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

/// A connected provider.
#[derive(Clone)]
pub(crate) enum Connection {
    Adc {
        project: String,
        location: String,
        provider: Vertex,
    },
    ChatGpt(SignIn),
    Key {
        kind: Kind,
        key: String,
        environment: bool,
    },
    Server(Server),
}

impl Connection {
    pub fn kind(&self) -> Kind {
        match self {
            Self::ChatGpt(_) => Kind::OpenAi,
            Self::Adc { .. } => Kind::Vertex,
            Self::Key { kind, .. } => *kind,
            Self::Server(_) => Kind::Server,
        }
    }

    /// How it is reached: the plan, a key rho keeps, the environment's, or the server's URL.
    pub fn how(&self) -> String {
        match self {
            Self::ChatGpt(_) => "ChatGPT plan".into(),
            Self::Adc {
                project, location, ..
            } => format!("ADC · {project}/{location}"),
            Self::Key {
                kind,
                environment: true,
                ..
            } => kind.env().unwrap_or_default().into(),
            Self::Key { .. } => "API key".into(),
            Self::Server(server) => server.url.clone(),
        }
    }

    pub fn label(&self) -> String {
        format!("{} · {}", self.kind().title(), self.how())
    }

    /// The provider, with rho's choices: summaries of OpenAI's reasoning to show, Anthropic's
    /// prompt cache, and how long to wait for a connection and between parts of a reply.
    fn provider(&self) -> Arc<dyn Provider> {
        let responses = |provider: Responses| {
            provider
                .reasoning_summary(ReasoningSummary::Auto)
                .connect_timeout(CONNECT_TIMEOUT)
                .read_timeout(READ_TIMEOUT)
        };
        let chat = |provider: OpenAi| {
            provider
                .connect_timeout(CONNECT_TIMEOUT)
                .read_timeout(READ_TIMEOUT)
        };
        let vertex = |p: Vertex| {
            Arc::new(
                p.connect_timeout(CONNECT_TIMEOUT)
                    .read_timeout(READ_TIMEOUT),
            )
        };
        match self {
            Self::Adc { provider, .. } => vertex(provider.clone()),
            Self::Key {
                kind: Kind::Vertex,
                key,
                ..
            } => vertex(Vertex::key(key)),
            Self::Key {
                kind: Kind::Gemini,
                key,
                ..
            } => Arc::new(
                Gemini::key(key)
                    .connect_timeout(CONNECT_TIMEOUT)
                    .read_timeout(READ_TIMEOUT),
            ),
            Self::ChatGpt(login) => Arc::new(responses(login.provider())),
            Self::Key {
                kind: Kind::OpenAi,
                key,
                ..
            } => Arc::new(responses(Responses::new(API_BASE).key(key))),
            Self::Key {
                kind: Kind::Anthropic,
                key,
                ..
            } => Arc::new(
                Anthropic::new(key)
                    .cache(true)
                    .connect_timeout(CONNECT_TIMEOUT)
                    .read_timeout(READ_TIMEOUT),
            ),
            Self::Key { key, .. } => Arc::new(chat(
                OpenAi::openrouter(key).header("X-OpenRouter-Title", "rho"),
            )),
            Self::Server(server) => {
                let mut provider = OpenAi::compatible(&server.url);
                if let Some(key) = &server.key {
                    provider = provider.key(key);
                }
                Arc::new(chat(provider))
            }
        }
    }

    /// The models it offers. An OpenAI key's list has ids alone; the others say what each model takes.
    async fn models(&self, provider: &dyn Provider) -> Result<Vec<Model>> {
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
                    images: true,
                    structured_output: true,
                })
                .collect()),
            Self::Key {
                kind: Kind::OpenAi,
                key,
                ..
            } => Ok(manifatura::auth::openai::api_models(key)
                .await?
                .iter()
                .map(|id| Model::api(id))
                .collect()),
            _ => {
                let kind = self.kind();
                let mut listed = provider
                    .models()
                    .await
                    .map_err(|e| anyhow::anyhow!(e.message))?;
                if matches!(kind, Kind::Vertex | Kind::Gemini) {
                    for id in crate::pricing::global().gemini_models(kind.name()) {
                        if !listed.iter().any(|m| m.id == id) {
                            let info = provider
                                .model_info(&id)
                                .unwrap_or_else(|| ModelInfo::new(id));
                            listed.push(info);
                        }
                    }
                }
                Ok(listed
                    .into_iter()
                    .map(|info| Model::listed(kind, info))
                    .collect())
            }
        }
    }
}

/// The providers connected, each with what talks to it.
#[derive(Clone, Default)]
pub(crate) struct Connections(Vec<(Connection, Arc<dyn Provider>)>);

impl Connections {
    pub fn load() -> Result<Self> {
        let path = path();
        let saved = if path.is_absolute() {
            read(&path)?
        } else {
            Saved::default()
        };
        let login = chatgpt();
        let signed_in = login.account().is_some();
        let mut saved = saved;
        if !saved.contains_key(Kind::Vertex.name()) && env_key(Kind::Vertex).is_none() {
            let (project, location) = vertex_target();
            if !project.is_empty() && !location.is_empty() {
                saved.insert(
                    Kind::Vertex.name().into(),
                    Access::Adc { project, location },
                );
            }
        }
        Ok(Self::resolve(&saved, env_key, login, signed_in))
    }

    fn resolve(
        saved: &Saved,
        env: impl Fn(Kind) -> Option<String>,
        login: SignIn,
        signed_in: bool,
    ) -> Self {
        let mut login = Some(login);
        let connections = Kind::ALL
            .into_iter()
            .filter_map(|kind| {
                // Unsaved, a provider is reached through the plan rho is signed in to, else its key in the
                // environment.
                let access = saved
                    .get(kind.name())
                    .cloned()
                    .or_else(|| (kind == Kind::OpenAi && signed_in).then_some(Access::ChatGpt))
                    .unwrap_or(Access::Environment);
                match access {
                    Access::Adc { project, location } if kind == Kind::Vertex => {
                        let provider = adc(&project, &location).ok()?;
                        Some(Connection::Adc {
                            project,
                            location,
                            provider,
                        })
                    }
                    Access::ChatGpt if kind == Kind::OpenAi && signed_in => {
                        login.take().map(Connection::ChatGpt)
                    }
                    Access::Key { key } => Some(Connection::Key {
                        kind,
                        key,
                        environment: false,
                    }),
                    Access::Environment => env(kind).map(|key| Connection::Key {
                        kind,
                        key,
                        environment: true,
                    }),
                    Access::Server(server) if kind == Kind::Server => {
                        Some(Connection::Server(server))
                    }
                    _ => None,
                }
            })
            .map(|c| {
                let provider = c.provider();
                (c, provider)
            })
            .collect();
        Self(connections)
    }

    /// Exactly `connections`, whatever is saved.
    #[cfg(test)]
    pub fn of(connections: Vec<Connection>) -> Self {
        Self(
            connections
                .into_iter()
                .map(|c| {
                    let provider = c.provider();
                    (c, provider)
                })
                .collect(),
        )
    }

    pub fn get(&self, kind: Kind) -> Option<&Connection> {
        self.iter().find(|c| c.kind() == kind)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Connection> {
        self.0.iter().map(|(c, _)| c)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// What is connected, in a line.
    pub fn label(&self) -> String {
        if self.is_empty() {
            return "No provider connected · /connect".into();
        }
        self.iter()
            .map(Connection::label)
            .collect::<Vec<_>>()
            .join(" · ")
    }

    /// Routes each provider's models through `registry`, and nothing else.
    pub fn register(&self, registry: &Models) {
        for kind in Kind::ALL {
            match self.0.iter().find(|(c, _)| c.kind() == kind) {
                Some((_, provider)) => registry.set(kind.name(), provider.clone()),
                None => {
                    registry.remove(kind.name());
                }
            }
        }
        // A plan or a server is not billed by the token: its calls cost nothing here.
        crate::pricing::global().set_unbilled(self.0.iter().filter_map(|(c, _)| match c {
            Connection::ChatGpt(_) | Connection::Server(_) => Some(c.kind().name().to_owned()),
            Connection::Key { .. } | Connection::Adc { .. } => None,
        }));
        // OpenAI's catalog says little of a model's limits; the plan's windows are set as its models load.
        registry.set_override(
            Kind::OpenAi.name(),
            ModelOverride::new()
                .context_window(272_000)
                .max_output(32_000),
        );
    }

    /// Every connected provider's models, and what kept any from listing them.
    pub async fn models(&self, registry: &Models) -> (Vec<Model>, Vec<String>) {
        let (mut models, mut problems) = (Vec::new(), Vec::new());
        let requests = self.0.iter().map(|(c, p)| c.models(p.as_ref()));
        let results = futures_util::future::join_all(requests).await;
        for ((connection, _), result) in self.0.iter().zip(results) {
            match result {
                Ok(listed) => models.extend(listed),
                Err(e) => problems.push(format!("{}: {e:#}", connection.kind().title())),
            }
        }
        for m in &models {
            if m.slug.starts_with("openai/")
                && let Some(window) = m.context_window
            {
                registry.set_override(
                    &m.slug,
                    ModelOverride::new()
                        .context_window(window)
                        .max_output(32_000),
                );
            }
        }
        (models, problems)
    }

    /// `server` in place of any server connected, as [`connect`] keeps it.
    pub fn set_server(&mut self, server: Server) {
        self.0.retain(|(c, _)| c.kind() != Kind::Server);
        let connection = Connection::Server(server);
        let provider = connection.provider();
        self.0.push((connection, provider));
        self.0.sort_by_key(|(c, _)| c.kind());
    }

    /// The models `server` lists, to check it answers before it is kept.
    pub async fn probe(server: &Server) -> Result<Vec<Model>> {
        let connection = Connection::Server(server.clone());
        let models = connection
            .models(connection.provider().as_ref())
            .await
            .with_context(|| format!("could not list {}'s models", server.url))?;
        ensure!(!models.is_empty(), "{} lists no models", server.url);
        Ok(models)
    }

    /// OpenAI keys and both Google APIs also accept explicit IDs missing from the catalog.
    pub fn offers(&self, catalog: &[Model], id: &str) -> bool {
        catalog.iter().any(|model| model.slug == id)
            || self.get(Kind::Vertex).is_some()
                && id.strip_prefix("google-vertex/").is_some_and(gemini_id)
            || self.get(Kind::Gemini).is_some() && id.strip_prefix("google/").is_some_and(gemini_id)
            || matches!(self.get(Kind::OpenAi), Some(Connection::Key { .. }))
                && id
                    .strip_prefix("openai/")
                    .is_some_and(|m| !m.is_empty() && !m.chars().any(char::is_whitespace))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(saved: &[(&str, Access)], env: &[Kind], signed_in: bool) -> Connections {
        let saved: Saved = saved
            .iter()
            .map(|(k, a)| ((*k).to_owned(), a.clone()))
            .collect();
        let env = |kind: Kind| env.contains(&kind).then(|| format!("{}-env", kind.name()));
        Connections::resolve(&saved, env, chatgpt(), signed_in)
    }

    #[tokio::test]
    async fn studio_lists_only_google_models_and_respects_disconnect() {
        let env = [Kind::Gemini];
        let c = resolve(&[], &env, false);
        assert_eq!(hows(&c), ["Google Gemini (AI Studio) · GEMINI_API_KEY"]);
        assert!(c.offers(&[], "google/gemini-new"));
        assert!(!c.offers(&[], "google/gemini-new/other"));
        assert!(!c.offers(&[], "google-vertex/gemini-new"));
        let (models, errors) = c.models(&Models::new()).await;
        assert!(errors.is_empty());
        assert!(models.iter().any(|m| m.slug == "google/gemini-2.5-flash"));
        assert!(resolve(&[("google", Access::Off)], &env, false).is_empty());
    }

    #[tokio::test]
    async fn vertex_lists_locally_with_either_method_and_respects_disconnect() {
        let env = [Kind::Vertex];
        let adc = Access::Adc {
            project: "test-project".into(),
            location: "global".into(),
        };
        let saved: Access = serde_json::from_str(&serde_json::to_string(&adc).unwrap()).unwrap();
        let project = resolve(&[("google-vertex", saved)], &env, false);
        assert_eq!(
            hows(&project),
            ["Google Vertex AI · ADC · test-project/global"]
        );
        let key = resolve(&[], &env, false);
        assert_eq!(hows(&key), ["Google Vertex AI · GOOGLE_CLOUD_API_KEY"]);
        for c in [project, key] {
            assert!(c.offers(&[], "google-vertex/gemini-4-neon"));
            assert!(!c.offers(&[], "google-vertex/gemini-"));
            assert!(!c.offers(&[], "google-vertex/gemini-4/other"));
            let (models, errors) = c.models(&Models::new()).await;
            assert!(errors.is_empty());
            assert!(
                models
                    .iter()
                    .any(|m| m.slug == "google-vertex/gemini-4-neon")
            );
        }
        assert!(resolve(&[("google-vertex", Access::Off)], &env, false).is_empty());
    }

    fn hows(c: &Connections) -> Vec<String> {
        c.iter().map(Connection::label).collect()
    }

    #[test]
    fn every_provider_connects_at_once_and_unsaved_ones_come_from_the_environment() {
        // Nothing saved: the plan rho is signed in to, then keys in the environment.
        let c = resolve(&[], &[Kind::OpenAi, Kind::Anthropic], true);
        assert_eq!(
            hows(&c),
            ["OpenAI · ChatGPT plan", "Anthropic · ANTHROPIC_API_KEY"]
        );
        let c = resolve(&[], &[Kind::OpenAi], false);
        assert_eq!(hows(&c), ["OpenAI · OPENAI_API_KEY"]);
        assert!(resolve(&[], &[], false).is_empty());

        let server = Server::new(" http://localhost:8080/v1/ ", Some(" ".into())).unwrap();
        assert_eq!(server.url, "http://localhost:8080/v1");
        assert_eq!(server.key, None, "a blank key is none");
        let c = resolve(
            &[
                ("openai", Access::Key { key: "k".into() }),
                ("anthropic", Access::Off),
                ("openrouter", Access::Key { key: "or".into() }),
                ("server", Access::Server(server.clone())),
            ],
            &[Kind::Anthropic],
            true,
        );
        // A saved choice wins over the plan and the environment; `off` stays off.
        assert_eq!(
            hows(&c),
            [
                "OpenAI · API key",
                "OpenRouter · API key",
                "OpenAI-compatible server · http://localhost:8080/v1"
            ]
        );
        assert!(c.get(Kind::Anthropic).is_none());
        // A plan rho is no longer signed in to connects nothing.
        assert!(resolve(&[("openai", Access::ChatGpt)], &[Kind::OpenAi], false).is_empty());
        assert!(Server::new("localhost:8080", None).is_err());
    }

    #[test]
    fn connections_are_saved_by_provider() {
        let saved: Saved = [
            ("openai".to_owned(), Access::ChatGpt),
            ("anthropic".to_owned(), Access::Key { key: "k".into() }),
            (
                "server".to_owned(),
                Access::Server(Server::new("http://h/v1", None).unwrap()),
            ),
        ]
        .into();
        let text = serde_json::to_value(&saved).unwrap();
        assert_eq!(
            text,
            serde_json::json!({
                "anthropic": {"method": "key", "key": "k"},
                "openai": {"method": "chat_gpt"},
                "server": {"method": "server", "url": "http://h/v1"}
            })
        );
        assert_eq!(serde_json::from_value::<Saved>(text).unwrap(), saved);
    }

    #[test]
    fn a_registry_routes_only_what_is_connected() {
        let registry = Models::new();
        resolve(&[], &[Kind::Anthropic, Kind::OpenRouter], false).register(&registry);
        assert!(registry.knows("anthropic/claude-opus-5-5"));
        assert!(registry.knows("openrouter/anthropic/claude-opus-5-5"));
        assert!(!registry.knows("openai/gpt-5.2"));
        // Claude's efforts are known without asking.
        let opus = registry.model_info("anthropic/claude-opus-5-5").unwrap();
        assert!(!opus.reasoning.accepts(Effort::Off));

        resolve(&[], &[Kind::Anthropic], false).register(&registry);
        assert!(
            !registry.knows("openrouter/x"),
            "a disconnected provider leaves"
        );
    }

    #[tokio::test]
    async fn a_server_lists_its_models_with_the_context_it_was_started_with() {
        let fake = fake::serve("qwen3.5-9b", 16_384, vec![]).await;
        let server = Server::new(&fake.url, None).unwrap();
        let connections = resolve(&[("server", Access::Server(server))], &[], false);
        let registry = Models::new();
        connections.register(&registry);
        let (models, problems) = connections.models(&registry).await;
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].slug, "server/qwen3.5-9b");
        assert_eq!(models[0].display_name, "qwen3.5-9b");
        assert_eq!(models[0].context_window, Some(16_384));
        assert!(connections.offers(&models, "server/qwen3.5-9b"));
        assert!(!connections.offers(&models, "openai/gpt-5.2"));
        let info = registry.model_info("server/qwen3.5-9b").unwrap();
        assert_eq!(info.context_window, Some(16_384));

        // llama-server names a model by its file unless started with --alias.
        let fake = fake::serve("/models/Qwen3.5-9B-Q4_K_M.gguf", 8_192, vec![]).await;
        let server = Server::new(&fake.url, None).unwrap();
        let connections = resolve(&[("server", Access::Server(server))], &[], false);
        let (models, _) = connections.models(&Models::new()).await;
        assert_eq!(models[0].slug, "server//models/Qwen3.5-9B-Q4_K_M.gguf");
        assert_eq!(models[0].display_name, "Qwen3.5-9B-Q4_K_M");

        let gone = Server::new("http://127.0.0.1:9/v1", None).unwrap();
        let connections = resolve(&[("server", Access::Server(gone))], &[], false);
        let (models, problems) = connections.models(&Models::new()).await;
        assert!(models.is_empty());
        assert!(
            problems[0].starts_with("OpenAI-compatible server: ")
                && problems[0].contains("127.0.0.1:9"),
            "{problems:?}"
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
