//! Every reqwest client starts here, so the whole build has one TLS stack:
//! rustls on ring.

use std::io;
use std::path::{Path, PathBuf};

use rustls::pki_types::{CertificateDer, pem::PemObject as _};

/// Failure to resolve an explicit trust store or build the HTTP client.
#[derive(Debug)]
pub enum BuildError {
    CaOverride {
        variable: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    Reqwest(reqwest::Error),
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CaOverride { variable, path, .. } => {
                write!(f, "could not load CA roots from {variable} ({path:?})")
            }
            Self::Reqwest(err) => std::fmt::Display::fmt(err, f),
        }
    }
}

impl std::error::Error for BuildError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::CaOverride { source, .. } => Some(source),
            Self::Reqwest(err) => std::error::Error::source(err),
        }
    }
}

/// A rustls builder using explicit CA overrides when set, otherwise the
/// platform store (bundled Mozilla roots on Android).
pub fn builder() -> Result<reqwest::ClientBuilder, BuildError> {
    Ok(select_builder()?.0)
}

fn select_builder() -> Result<(reqwest::ClientBuilder, bool), BuildError> {
    if let Some(roots) = explicit_roots()? {
        return Ok((platform_builder().tls_certs_only(roots), false));
    }
    #[cfg(target_os = "android")]
    return Ok((bundled_roots_builder(), false));
    #[cfg(not(target_os = "android"))]
    Ok((platform_builder(), true))
}

fn explicit_roots() -> Result<Option<Vec<reqwest::Certificate>>, BuildError> {
    const FILE: &str = "SSL_CERT_FILE";
    const DIR: &str = "SSL_CERT_DIR";
    let file = std::env::var_os(FILE);
    let dirs = std::env::var_os(DIR);
    if file.is_none() && dirs.is_none() {
        return Ok(None);
    }

    let mut roots = Vec::new();
    if let Some(file) = file {
        let path = PathBuf::from(file);
        collect_certs(FILE, &path, &mut roots, |roots| read_pem(&path, roots))?;
    }
    if let Some(dirs) = dirs {
        if dirs.is_empty() {
            return Err(BuildError::CaOverride {
                variable: DIR,
                path: PathBuf::new(),
                source: io::Error::new(io::ErrorKind::InvalidInput, "empty CA directory override"),
            });
        }
        for path in std::env::split_paths(&dirs) {
            collect_certs(DIR, &path, &mut roots, |roots| {
                for entry in std::fs::read_dir(&path)? {
                    let entry = entry?.path();
                    if std::fs::metadata(&entry)?.is_file() {
                        read_pem(&entry, roots)?;
                    }
                }
                Ok(())
            })?;
        }
    }
    Ok(Some(roots))
}

fn read_pem(path: &Path, roots: &mut Vec<reqwest::Certificate>) -> io::Result<()> {
    let bytes = std::fs::read(path)?;
    let mut store = rustls::RootCertStore::empty();
    for certificate in CertificateDer::pem_slice_iter(&bytes) {
        let certificate =
            certificate.map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        store
            .add(CertificateDer::from(certificate.as_ref()))
            .map_err(io::Error::other)?;
        store.roots.clear();
        roots.push(reqwest::Certificate::from_der(certificate.as_ref()).map_err(io::Error::other)?);
    }
    Ok(())
}

fn collect_certs(
    variable: &'static str,
    path: &Path,
    roots: &mut Vec<reqwest::Certificate>,
    read: impl FnOnce(&mut Vec<reqwest::Certificate>) -> io::Result<()>,
) -> Result<(), BuildError> {
    let before = roots.len();
    let loaded = if path.as_os_str().is_empty() {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty CA override path",
        ))
    } else {
        read(roots)
    };
    loaded
        .and_then(|()| {
            if roots.len() == before {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "no CA certificates found",
                ))
            } else {
                Ok(())
            }
        })
        .map_err(|source| BuildError::CaOverride {
            variable,
            path: path.to_owned(),
            source,
        })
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
/// or `SSL_CERT_DIR` overrides never fall back, including on Android.
/// `configure` may run twice and must apply the same settings each time.
pub fn build(
    mut configure: impl FnMut(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
) -> Result<reqwest::Client, BuildError> {
    let (builder, allow_fallback) = select_builder()?;
    let result = configure(builder).build();
    if result.is_err() && allow_fallback && platform_builder().build().is_err() {
        return configure(bundled_roots_builder())
            .build()
            .map_err(BuildError::Reqwest);
    }
    result.map_err(BuildError::Reqwest)
}

/// Build a client without caller-specific settings.
pub fn client() -> Result<reqwest::Client, BuildError> {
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

    #[test]
    fn explicit_empty_ca_store_does_not_fall_back() {
        const CHILD: &str = "HARBOR_HTTP_CLIENT_EMPTY_CA_STORE_TEST";
        if let Some(case) = std::env::var_os(CHILD) {
            let err = super::build(std::convert::identity).unwrap_err();
            let expected = case.to_str().unwrap();
            assert!(
                matches!(err, super::BuildError::CaOverride { variable, .. } if variable == expected)
            );
            return;
        }

        for variable in ["SSL_CERT_DIR", "SSL_CERT_FILE"] {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::explicit_empty_ca_store_does_not_fall_back",
                ])
                .env(CHILD, variable)
                .env_remove("SSL_CERT_FILE")
                .env_remove("SSL_CERT_DIR")
                .env(variable, "")
                .status()
                .unwrap();
            assert!(status.success(), "{variable}");
        }
    }
}
