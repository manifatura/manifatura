//! Google Application Default Credentials for Vertex AI.
use google_cloud_auth::credentials::{AccessTokenCredentials, Builder};
use manifatura_core::{ErrorKind, ProviderError};
use manifatura_providers::vertex::{BearerFuture, Credentials};
use tokio::sync::Mutex;

/// Discover credentials on first use. The Google SDK caches and refreshes tokens.
#[derive(Default, Debug)]
pub struct ApplicationDefault(Mutex<Option<AccessTokenCredentials>>);

fn auth_error(e: impl std::fmt::Display) -> ProviderError {
    ProviderError::new(
        ErrorKind::Auth,
        format!(
            "Google ADC: {e}. Check GOOGLE_APPLICATION_CREDENTIALS or run `gcloud auth application-default login`."
        ),
    )
}

impl Credentials for ApplicationDefault {
    fn bearer(&self, refused: bool) -> BearerFuture<'_> {
        Box::pin(async move {
            let mut cache = self.0.lock().await;
            if refused {
                *cache = None;
            }
            let credentials = match cache.as_ref() {
                Some(c) => c.clone(),
                None => {
                    let _ = rustls::crypto::ring::default_provider().install_default();
                    let c = Builder::default()
                        .with_scopes(["https://www.googleapis.com/auth/cloud-platform"])
                        .build_access_token_credentials()
                        .map_err(auth_error)?;
                    *cache = Some(c.clone());
                    c
                }
            };
            drop(cache);
            Ok(credentials.access_token().await.map_err(auth_error)?.token)
        })
    }
}
