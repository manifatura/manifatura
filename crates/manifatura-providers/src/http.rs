//! Shared HTTP plumbing: the client, sending a request once, error classification,
//! and the channel-backed event stream every provider returns.

use std::future::Future;
use std::sync::OnceLock;
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use manifatura_core::{Abort, ErrorKind, ProviderError, Response, StreamEvent};
use tokio::sync::mpsc;

/// A provider's HTTP client and the timeouts the app set on it. With none set, providers share
/// one client without timeouts: a stalled call waits until it is aborted.
#[derive(Clone, Default)]
pub(crate) struct Http {
    connect: Option<Duration>,
    read: Option<Duration>,
    own: Option<reqwest::Client>,
}

impl std::fmt::Debug for Http {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Http")
            .field("connect_timeout", &self.connect)
            .field("read_timeout", &self.read)
            .finish()
    }
}

impl Http {
    pub(crate) fn connect_timeout(&mut self, d: Duration) {
        self.connect = Some(d);
        self.own = Some(build(self.connect, self.read));
    }

    pub(crate) fn read_timeout(&mut self, d: Duration) {
        self.read = Some(d);
        self.own = Some(build(self.connect, self.read));
    }

    pub(crate) fn client(&self) -> reqwest::Client {
        match &self.own {
            Some(c) => c.clone(),
            None => {
                static SHARED: OnceLock<reqwest::Client> = OnceLock::new();
                SHARED.get_or_init(|| build(None, None)).clone()
            }
        }
    }
}

fn build(connect: Option<Duration>, read: Option<Duration>) -> reqwest::Client {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut b = reqwest::Client::builder();
    if let Some(d) = connect {
        b = b.connect_timeout(d);
    }
    // Per read, so a long generation is fine and a stalled stream fails.
    if let Some(d) = read {
        b = b.read_timeout(d);
    }
    b.build().expect("HTTP client")
}

pub(crate) enum SendError {
    Aborted,
    Failed(ProviderError),
}

/// Sends a request once. Only a successful response is returned; a failure carries the wait
/// the provider asked for (`retry-after`), and retrying is the app's (a `ModelError` hook).
pub(crate) async fn send(
    build: impl Fn() -> reqwest::RequestBuilder,
    abort: &Abort,
) -> Result<reqwest::Response, SendError> {
    tokio::select! {
        // First, so a call stopped before this, as while its token was refreshed, sends nothing.
        biased;
        _ = abort.aborted() => Err(SendError::Aborted),
        r = answer(build()) => r,
    }
}

async fn answer(request: reqwest::RequestBuilder) -> Result<reqwest::Response, SendError> {
    match request.send().await {
        Ok(resp) if resp.status().is_success() => Ok(resp),
        Ok(resp) => {
            let status = resp.status().as_u16();
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|s| s.is_finite() && *s >= 0.0)
                .map(Duration::from_secs_f64);
            let body = resp.text().await.unwrap_or_default();
            let mut e = classify(status, &body);
            e.retry_after = retry_after;
            Err(SendError::Failed(e))
        }
        Err(e) => Err(SendError::Failed(ProviderError::new(
            ErrorKind::Network,
            error_chain(&e),
        ))),
    }
}

pub(crate) fn error_chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut src = e.source();
    while let Some(c) = src {
        s.push_str(": ");
        s.push_str(&c.to_string());
        src = c.source();
    }
    s
}

pub(crate) fn classify(status: u16, body: &str) -> ProviderError {
    let lower = body.to_ascii_lowercase();
    let overflow = [
        "prompt is too long",
        "context_length_exceeded",
        "maximum context length",
        "context window",
        "too many tokens",
        "exceeds the context",
        "exceeds the maximum number of tokens allowed",
        "request too large",
    ]
    .iter()
    .any(|m| lower.contains(m));
    let kind = match status {
        _ if overflow => ErrorKind::ContextOverflow,
        401 | 403 => ErrorKind::Auth,
        408 => ErrorKind::Network,
        429 => ErrorKind::RateLimited,
        500..=599 => ErrorKind::Server,
        400..=499 => ErrorKind::InvalidRequest,
        _ => ErrorKind::Other,
    };
    let mut body = body.trim().to_string();
    if body.len() > 2000 {
        let cut = body.floor_char_boundary(2000);
        body.truncate(cut);
        body.push('…');
    }
    ProviderError::new(kind, format!("HTTP {status}: {body}"))
}

/// Runs `f` on a task and exposes what it sends as the provider stream. The signal `f` gets fires
/// when `abort` does, and when the stream is dropped: nobody reads the reply then, so its request
/// has to end too.
///
/// The task is told to stop rather than cancelled. A sign-in may be refreshing its token, and one
/// cut off between spending its refresh token and saving the next would be lost.
pub(crate) fn spawn_stream<F, Fut>(abort: Abort, f: F) -> BoxStream<'static, StreamEvent>
where
    F: FnOnce(mpsc::Sender<StreamEvent>, Abort) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (tx, rx) = mpsc::channel(64);
    // Not `abort` itself, which may be a whole turn's.
    let stop = Abort::new();
    let run = f(tx.clone(), stop.clone());
    tokio::spawn(async move {
        let mut run = std::pin::pin!(run);
        tokio::select! {
            biased;
            _ = abort.aborted() => {}
            _ = tx.closed() => {}
            _ = &mut run => return,
        }
        stop.abort();
        run.await;
    });
    futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|e| (e, rx)) })
        .boxed()
}

/// Sends the final response.
pub(crate) async fn finish(tx: &mpsc::Sender<StreamEvent>, r: Response) {
    let _ = tx.send(StreamEvent::Done(r)).await;
}
