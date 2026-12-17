//! Single-shot, non-loop model generation helpers: plain text and typed structured JSON outputs.
//!
//! Built strictly on [`Provider::stream`] and
//! [`OutputFormat`], with no hidden retries or session state.

use std::fmt;

use futures_util::StreamExt;
use manifatura_core::{
    Abort, ModelRequest, OutputFormat, Provider, ProviderError, Response, StopReason, StreamEvent,
    Usage, schema_for,
};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// The typed value produced by [`generate_object`] or [`generate_json`], alongside usage and the
/// raw provider [`Response`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Generated<T> {
    /// The deserialized value.
    pub value: T,
    /// Token usage reported by the provider.
    pub usage: Usage,
    /// The full provider response.
    pub response: Response,
}

/// Errors returned by [`generate_text`], [`generate_json`], and [`generate_object`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum GenerateError {
    /// The provider failed to answer.
    Provider(ProviderError),
    /// The call was aborted before finishing.
    Aborted,
    /// The provider stream ended without a `StreamEvent::Done` response.
    EmptyResponse,
    /// The model's text output did not deserialize as `T`.
    InvalidJson {
        /// The raw text the model returned.
        raw: String,
        /// The deserialization error message.
        error: String,
    },
}

impl fmt::Display for GenerateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Provider(e) => write!(f, "provider error ({:?}): {}", e.kind, e.message),
            Self::Aborted => f.write_str("generation aborted"),
            Self::EmptyResponse => f.write_str("provider stream ended without a final response"),
            Self::InvalidJson { error, .. } => {
                write!(f, "model output did not parse as expected JSON: {error}")
            }
        }
    }
}

impl std::error::Error for GenerateError {}

impl From<ProviderError> for GenerateError {
    fn from(e: ProviderError) -> Self {
        Self::Provider(e)
    }
}

/// Runs one `ModelRequest` outside a session loop and collects the final [`Response`].
pub async fn generate_text(
    provider: &dyn Provider,
    req: ModelRequest,
    abort: Abort,
) -> Result<Response, GenerateError> {
    let mut stream = provider.stream(req, abort);
    let mut done = None;
    while let Some(ev) = stream.next().await {
        if let StreamEvent::Done(resp) = ev {
            done = Some(resp);
        }
    }
    let resp = done.ok_or(GenerateError::EmptyResponse)?;
    match &resp.stop {
        StopReason::Aborted => Err(GenerateError::Aborted),
        StopReason::Error(e) => Err(GenerateError::Provider(e.clone())),
        _ => Ok(resp),
    }
}

/// Runs one `ModelRequest` with an explicit JSON Schema [`OutputFormat`] and parses the reply as
/// `T`.
///
/// If `req.output` is already set, that format is kept; otherwise `OutputFormat::json_schema` is
/// applied using `name` and `schema`.
pub async fn generate_json<T: DeserializeOwned>(
    provider: &dyn Provider,
    mut req: ModelRequest,
    name: impl Into<String>,
    schema: Value,
    abort: Abort,
) -> Result<Generated<T>, GenerateError> {
    if req.output.is_none() {
        req.output = Some(OutputFormat::json_schema(name, schema));
    }
    let response = generate_text(provider, req, abort).await?;
    let raw = response.message.text();
    let value: T = serde_json::from_str(raw.trim()).map_err(|e| GenerateError::InvalidJson {
        raw: raw.clone(),
        error: e.to_string(),
    })?;
    let usage = response.usage.clone();
    Ok(Generated {
        value,
        usage,
        response,
    })
}

/// Runs one `ModelRequest` constrained by `T`'s derived [`JsonSchema`] and parses the reply as `T`.
///
/// ```no_run
/// # async fn demo(provider: &dyn manifatura_core::Provider) -> Result<(), manifatura_kit::GenerateError> {
/// use manifatura_core::{Abort, Message, ModelRequest};
/// use manifatura_kit::generate_object;
/// use schemars::JsonSchema;
/// use serde::Deserialize;
///
/// #[derive(Deserialize, JsonSchema)]
/// struct Route {
///     category: String,
/// }
///
/// let req = ModelRequest::new("openai/gpt-5", vec![Message::user("Billing question")]);
/// let out = generate_object::<Route>(provider, req, Abort::new()).await?;
/// println!("{}", out.value.category);
/// # Ok(()) }
/// ```
pub async fn generate_object<T: DeserializeOwned + JsonSchema>(
    provider: &dyn Provider,
    req: ModelRequest,
    abort: Abort,
) -> Result<Generated<T>, GenerateError> {
    let schema = schema_for::<T>();
    let name = short_type_name::<T>();
    generate_json(provider, req, name, schema, abort).await
}

fn short_type_name<T>() -> String {
    let full = std::any::type_name::<T>();
    let base = full.split('<').next().unwrap_or(full);
    let short = base.rsplit("::").next().unwrap_or("output");
    let safe: String = short
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if safe.is_empty() {
        "output".into()
    } else {
        safe
    }
}
