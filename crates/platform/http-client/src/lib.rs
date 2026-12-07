//! Every reqwest client starts here, so the whole build has one TLS stack:
//! rustls on ring.

/// A reqwest client builder on rustls with the ring provider. Desktop and
/// servers verify against the platform trust store. Android trusts only the
/// bundled Mozilla roots, because its platform verifier needs JNI setup, so a
/// server chained to an OEM or user-installed root fails there.
pub fn builder() -> reqwest::ClientBuilder {
    #[cfg(target_os = "android")]
    return bundled_roots_builder();
    #[cfg(not(target_os = "android"))]
    platform_builder()
}

fn platform_builder() -> reqwest::ClientBuilder {
    // Err only means a provider is already installed.
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::builder().tls_backend_rustls()
}

fn bundled_roots_builder() -> reqwest::ClientBuilder {
    platform_builder().tls_certs_only(
        webpki_root_certs::TLS_SERVER_ROOT_CERTS
            .iter()
            .filter_map(|cert| reqwest::Certificate::from_der(cert).ok()),
    )
}

/// Build a client with platform roots, falling back to bundled Mozilla roots
/// only when the default platform store cannot load. Explicit `SSL_CERT_FILE`
/// or `SSL_CERT_DIR` overrides never fall back. Android always uses bundled
/// roots. `configure` may run twice and must apply the same settings each time.
pub fn build(
    mut configure: impl FnMut(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
) -> Result<reqwest::Client, reqwest::Error> {
    let result = configure(builder()).build();
    #[cfg(not(target_os = "android"))]
    if result.is_err()
        && std::env::var_os("SSL_CERT_FILE").is_none()
        && std::env::var_os("SSL_CERT_DIR").is_none()
        && platform_builder().build().is_err()
    {
        return configure(bundled_roots_builder()).build();
    }
    result
}

/// Build a client without caller-specific settings.
pub fn client() -> Result<reqwest::Client, reqwest::Error> {
    build(std::convert::identity)
}

/// An error with its causes. reqwest's own text for a failed build is only
/// "builder error"; the reason, such as no readable CA store, is a source.
pub fn error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    std::iter::successors(Some(err), |e| e.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

#[cfg(test)]
mod tests {
    #[test]
    fn builds_without_a_preinstalled_provider() {
        super::client().expect("client builds");
    }

    #[test]
    fn error_chain_keeps_the_cause() {
        let err = super::build(|builder| {
            builder
                .tls_version_min(reqwest::tls::Version::TLS_1_3)
                .tls_version_max(reqwest::tls::Version::TLS_1_2)
        })
        .unwrap_err();
        assert!(super::error_chain(&err).contains("empty supported tls versions"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn explicit_empty_ca_store_does_not_fall_back() {
        const CHILD: &str = "HARBOR_HTTP_CLIENT_EMPTY_CA_STORE_TEST";
        if std::env::var_os(CHILD).is_some() {
            assert!(
                super::client().is_err(),
                "explicit CA roots must not fall back"
            );
            return;
        }

        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::explicit_empty_ca_store_does_not_fall_back",
            ])
            .env(CHILD, "1")
            .env("SSL_CERT_FILE", "/dev/null")
            .env("SSL_CERT_DIR", "/dev/null")
            .status()
            .unwrap();
        assert!(status.success());
    }
}
