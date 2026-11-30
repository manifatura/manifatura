//! The active model connection is independent of the workspace and the session's model ID.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result, ensure};
use manifatura::auth::openai::{API_BASE, SignIn};
use manifatura::providers::{Models, responses::Responses};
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

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Method {
    ChatGpt,
    SavedKey,
    Environment,
    Disconnected,
}

#[derive(Default, Deserialize, Serialize)]
struct Saved {
    active: Option<Method>,
    key: Option<String>,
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
    if method == Method::Disconnected && previous == Some(Method::SavedKey) {
        saved.key = None;
    }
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
            _ => Self::Disconnected,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::ChatGpt(_) => "ChatGPT plan",
            Self::ApiKey {
                environment: true, ..
            } => "OpenAI API (environment)",
            Self::ApiKey { .. } => "OpenAI API (saved key)",
            Self::Disconnected => "No provider connected · /connect",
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
            Self::ChatGpt(_) => catalog.iter().any(|model| model.slug == id),
            Self::Disconnected => false,
        }
    }

    fn routes(&self, catalog: &[Model]) -> Models {
        let provider = match self {
            Self::ChatGpt(login) => login.provider(),
            Self::ApiKey { key, .. } => Responses::new(API_BASE).key(key),
            Self::Disconnected => return Models::new(),
        };
        let mut routes = Models::new().with("openai", provider).with_info(
            "openai",
            ModelInfo {
                context_window: 272_000,
                max_output: 32_000,
            },
        );
        for m in catalog {
            if let Some(context_window) = m.context_window {
                routes = routes.with_info(
                    &m.slug,
                    ModelInfo {
                        context_window,
                        max_output: 32_000,
                    },
                );
            }
        }
        routes
    }
}

/// Sessions and subagents share the selected connection; changing it doesn't reopen the workspace.
#[derive(Clone, Default)]
pub(crate) struct Router(Arc<RwLock<Models>>);

impl Router {
    pub fn update(&self, connection: &Connection, catalog: &[Model]) {
        *self.0.write().unwrap() = connection.routes(catalog);
    }
}

impl Provider for Router {
    fn stream(&self, mut req: ModelRequest, abort: Abort) -> BoxStream<'static, StreamEvent> {
        req.model = qualified(&req.model);
        self.0.read().unwrap().stream(req, abort)
    }

    fn model_info(&self, model: &str) -> Option<ModelInfo> {
        self.0.read().unwrap().model_info(&qualified(model))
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
}
