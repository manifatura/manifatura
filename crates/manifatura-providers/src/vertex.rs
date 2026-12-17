//! Native Gemini streaming on Google Vertex AI.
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
use std::time::Duration;
use tokio::sync::mpsc;

/// Gemini on Vertex AI. Register under `google-vertex` in a model registry.
#[derive(Clone)]
pub struct Vertex {
    base: String,
    key: String,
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
            key: key.into(),
            http: http::Http::default(),
        }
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
        let url = format!(
            "{}/publishers/google/models/{}:streamGenerateContent?alt=sse",
            self.base, req.model
        );
        let body = gemini::body(&req).to_string();
        let send = || {
            self.http
                .client()
                .post(&url)
                .header("x-goog-api-key", &self.key)
                .header("content-type", "application/json")
                .body(body.clone())
        };
        let response = match http::send(send, &abort).await {
            Ok(r) => r,
            Err(SendError::Aborted) => return acc.finish(Some(StopReason::Aborted)),
            Err(SendError::Failed(e)) => return Response::failed(e),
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
                Response::error(ErrorKind::Network, "incomplete Vertex stream")
            }
            _ => acc.finish(None),
        }
    }
}

impl Provider for Vertex {
    fn stream(&self, req: ModelRequest, abort: Abort) -> BoxStream<'static, StreamEvent> {
        let this = self.clone();
        http::spawn_stream(move |tx| async move {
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
