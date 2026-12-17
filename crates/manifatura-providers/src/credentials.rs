use manifatura_core::ProviderError;

/// A future returned by [`Credentials::bearer`].
pub type BearerFuture<'a> = futures_util::future::BoxFuture<'a, Result<String, ProviderError>>;

/// Where a provider gets its bearer token.
pub trait Credentials: Send + Sync {
    /// Refresh before answering when `refused` indicates a previous HTTP 401.
    fn bearer(&self, refused: bool) -> BearerFuture<'_>;
}
