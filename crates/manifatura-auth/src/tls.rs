//! The certificates an HTTP client trusts.

/// Builds the client `builder` describes. It trusts the system's CA certificates or, on a machine that has none, as
/// in many minimal containers, the bundled Mozilla ones: without any, no client can be built, not even one for a
/// plain `http://` server.
pub(crate) fn build(
    builder: impl Fn() -> reqwest::ClientBuilder,
) -> reqwest::Result<reqwest::Client> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    builder().build().or_else(|_| {
        let bundled = webpki_root_certs::TLS_SERVER_ROOT_CERTS
            .iter()
            .filter_map(|der| reqwest::Certificate::from_der(der).ok());
        builder().tls_certs_only(bundled).build()
    })
}
