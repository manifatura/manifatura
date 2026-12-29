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

#[cfg(test)]
mod tests {
    /// Runs itself again with the system's certificates out of reach, since they are found through the environment.
    #[test]
    fn a_client_is_built_without_system_certificates() {
        const NAME: &str = "tls::tests::a_client_is_built_without_system_certificates";
        const NONE: &str = "/there/is/no/such/path";
        if std::env::var("SSL_CERT_FILE").is_ok_and(|v| v == NONE) {
            // Where the environment decides, as on Linux, this is what failed.
            let _ = rustls::crypto::ring::default_provider().install_default();
            #[cfg(target_os = "linux")]
            assert!(reqwest::Client::builder().build().is_err());
            super::build(reqwest::Client::builder).unwrap();
            return;
        }
        let run = std::process::Command::new(std::env::current_exe().unwrap())
            .args([NAME, "--exact"])
            .env("SSL_CERT_FILE", NONE)
            .env("SSL_CERT_DIR", NONE)
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&run.stdout);
        assert!(run.status.success() && out.contains("1 passed"), "{out}");
    }
}
