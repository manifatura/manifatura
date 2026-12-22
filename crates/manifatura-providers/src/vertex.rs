//! Native Gemini streaming on Google Vertex AI and the Gemini Developer API.
pub use crate::credentials::{BearerFuture, Credentials};
use crate::{
    acc::Acc,
    gemini,
    http::{self, SendError},
    sse::{self, ReadEnd},
};
use futures_util::{future::BoxFuture, stream::BoxStream};
use manifatura_core::{
    Abort, ErrorKind, ModelInfo, ModelRequest, Provider, ProviderError, Response, StopReason,
    StreamEvent,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

#[derive(Clone)]
enum Auth {
    #[cfg(feature = "gemini")]
    Studio(String),
    Key(String),
    Project {
        path: String,
        credentials: Arc<dyn Credentials>,
    },
}

/// Gemini on Vertex AI. Register under `google-vertex` in a model registry.
#[derive(Clone)]
pub struct Vertex {
    base: String,
    auth: Auth,
    http: http::Http,
}

impl std::fmt::Debug for Vertex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vertex")
            .field("http", &self.http)
            .finish_non_exhaustive()
    }
}

impl Vertex {
    /// Vertex express mode, authenticated with a Google Cloud API key.
    pub fn key(key: impl Into<String>) -> Self {
        Self {
            base: "https://aiplatform.googleapis.com/v1".into(),
            auth: Auth::Key(key.into()),
            http: http::Http::default(),
        }
    }
    /// A Google Cloud project and region (or `global`), with refreshable credentials.
    pub fn project(
        project: &str,
        location: &str,
        credentials: impl Credentials + 'static,
    ) -> Result<Self, ProviderError> {
        for label in [project, location] {
            if label.is_empty()
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err(ProviderError::new(
                    ErrorKind::InvalidRequest,
                    "invalid Vertex project or location",
                ));
            }
        }
        let prefix = if location == "global" {
            String::new()
        } else {
            format!("{location}-")
        };
        Ok(Self {
            base: format!("https://{prefix}aiplatform.googleapis.com/v1"),
            auth: Auth::Project {
                path: format!("/projects/{project}/locations/{location}/publishers/google"),
                credentials: Arc::new(credentials),
            },
            http: http::Http::default(),
        })
    }
    /// Replace the API root, including its version, for a proxy or test server.
    pub fn base_url(mut self, base: impl Into<String>) -> Self {
        self.base = base.into().trim_end_matches('/').into();
        self
    }
    /// Limit connection setup time.
    pub fn connect_timeout(mut self, d: Duration) -> Self {
        self.http.connect_timeout(d);
        self
    }
    /// Limit the wait between reads.
    pub fn read_timeout(mut self, d: Duration) -> Self {
        self.http.read_timeout(d);
        self
    }

    async fn run(
        &self,
        req: ModelRequest,
        abort: Abort,
        tx: &mpsc::Sender<StreamEvent>,
    ) -> Response {
        let mut acc = Acc::default();
        let path = match &self.auth {
            #[cfg(feature = "gemini")]
            Auth::Studio(_) => "",
            Auth::Key(_) => "/publishers/google",
            Auth::Project { path, .. } => path,
        };
        let url = format!(
            "{}{path}/models/{}:streamGenerateContent?alt=sse",
            self.base, req.model
        );
        let body = match gemini::body(&req) {
            Ok(b) => b.to_string(),
            Err(e) => return Response::failed(e),
        };
        let mut refused = false;
        let response = loop {
            let request = self
                .http
                .client()
                .post(&url)
                .header("content-type", "application/json")
                .body(body.clone());
            let request = match &self.auth {
                #[cfg(feature = "gemini")]
                Auth::Studio(key) => request.header("x-goog-api-key", key),
                Auth::Key(key) => request.header("x-goog-api-key", key),
                Auth::Project { credentials, .. } => tokio::select! {
                    _=abort.aborted()=>return acc.finish(Some(StopReason::Aborted)),
                    token=credentials.bearer(refused)=>match token {
                        Ok(token)=>request.bearer_auth(token),
                        Err(e)=>return Response::failed(e),
                    }
                },
            };
            match http::send(|| request.try_clone().expect("buffered request"), &abort).await {
                Ok(r) => break r,
                Err(SendError::Aborted) => return acc.finish(Some(StopReason::Aborted)),
                Err(SendError::Failed(e))
                    if !refused
                        && matches!(self.auth, Auth::Project { .. })
                        && e.message.starts_with("HTTP 401:") =>
                {
                    refused = true
                }
                Err(SendError::Failed(mut e)) => {
                    if matches!(self.auth, Auth::Key(_))
                        && e.message.starts_with("HTTP 403:")
                        && e.message.contains("API_KEY_SERVICE_BLOCKED")
                    {
                        e.message.insert_str(0, "This key cannot access Vertex AI. For an AI Studio key, use Google Gemini (AI Studio) instead. ");
                    }
                    return Response::failed(e);
                }
            }
        };
        let mut error = None;
        let end = sse::read(response, &abort, tx, |event, events| {
            error = gemini::chunk(&event.data, &mut acc, events, req.messages.len()).err();
            error.is_none()
        })
        .await;
        if let Some(e) = error {
            return Response::failed(e);
        }
        match end {
            ReadEnd::Network(e) => Response::error(ErrorKind::Network, e),
            ReadEnd::Aborted | ReadEnd::Closed => acc.finish(Some(StopReason::Aborted)),
            _ if acc.stop.is_none() => {
                Response::error(ErrorKind::Network, "incomplete Gemini stream")
            }
            _ => acc.finish(None),
        }
    }
}

impl Provider for Vertex {
    fn stream(&self, req: ModelRequest, abort: Abort) -> BoxStream<'static, StreamEvent> {
        let this = self.clone();
        http::spawn_stream(abort, move |tx, abort| async move {
            http::finish(&tx, this.run(req, abort, &tx).await).await
        })
    }
    fn model_info(&self, id: &str) -> Option<ModelInfo> {
        gemini::info(id)
    }
    fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, ProviderError>> {
        Box::pin(async {
            Ok(gemini::MODELS
                .iter()
                .filter_map(|id| gemini::info(id))
                .collect())
        })
    }
}

/// Gemini Developer API with an AI Studio key. Register under `google`.
#[cfg(feature = "gemini")]
#[derive(Clone, Debug)]
pub struct Gemini(Vertex);

#[cfg(feature = "gemini")]
impl Gemini {
    /// Authenticate with an AI Studio API key.
    pub fn key(key: impl Into<String>) -> Self {
        Self(Vertex {
            base: "https://generativelanguage.googleapis.com/v1beta".into(),
            auth: Auth::Studio(key.into()),
            http: http::Http::default(),
        })
    }

    /// Replace the versioned API root for a proxy or test server.
    pub fn base_url(self, base: impl Into<String>) -> Self {
        Self(self.0.base_url(base))
    }

    /// Limit connection setup time.
    pub fn connect_timeout(self, d: Duration) -> Self {
        Self(self.0.connect_timeout(d))
    }

    /// Limit the wait between reads.
    pub fn read_timeout(self, d: Duration) -> Self {
        Self(self.0.read_timeout(d))
    }
}

#[cfg(feature = "gemini")]
impl Provider for Gemini {
    fn stream(&self, req: ModelRequest, abort: Abort) -> BoxStream<'static, StreamEvent> {
        self.0.stream(req, abort)
    }

    fn model_info(&self, id: &str) -> Option<ModelInfo> {
        self.0.model_info(id)
    }

    fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, ProviderError>> {
        self.0.models()
    }
}
