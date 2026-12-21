//! A Let's Encrypt certificate obtained through ACME (TLS-ALPN-01 challenge),
//! renewed in the background while the server runs.

use std::{io, path::Path, sync::Arc};

use futures_util::StreamExt;
use rustls::crypto::ring;
use rustls_acme::{AcmeConfig, caches::DirCache};

use super::{
    AcmeSettings,
    tls::{Certificates, TlsError, with_defaults},
};

#[derive(Debug, thiserror::Error)]
pub enum AcmeError {
    #[error("cannot create the ACME cache directory {path}: {source}")]
    CreateCache { path: String, source: io::Error },
    #[error(
        "the ACME cache directory {0} can be read by other users, and it holds private keys: run `chmod 700` on it"
    )]
    OpenCache(String),
    #[error(transparent)]
    Tls(#[from] TlsError),
}

/// Certificates served from the ACME state, which a background task keeps
/// current: it loads the cached certificate, orders one when missing or close
/// to expiry, and answers the validation through `challenge`.
pub fn certificates(settings: &AcmeSettings) -> Result<Certificates, AcmeError> {
    let directory = if settings.staging {
        rustls_acme::acme::LETS_ENCRYPT_STAGING_DIRECTORY
    } else {
        rustls_acme::acme::LETS_ENCRYPT_PRODUCTION_DIRECTORY
    };
    certificates_from(settings, directory)
}

/// Same as [`certificates`], from the ACME server at `directory`.
fn certificates_from(settings: &AcmeSettings, directory: &str) -> Result<Certificates, AcmeError> {
    private_directory(&settings.cache)?;
    let provider = Arc::new(ring::default_provider());
    let mut state = AcmeConfig::new_with_provider(&settings.domains, provider.clone())
        .contact(
            settings
                .contact
                .iter()
                .map(|contact| format!("mailto:{contact}")),
        )
        .cache(DirCache::new(settings.cache.clone()))
        .directory(directory)
        .state();

    let main = with_defaults(|builder| Ok(builder.with_cert_resolver(state.resolver())))?;
    let challenge = state.challenge_rustls_config_with_provider(provider);

    let domains = settings.domains.join(", ");
    let staging = settings.staging;
    tokio::spawn(async move {
        while let Some(event) = state.next().await {
            match event {
                Ok(event) => tracing::info!(%domains, staging, "ACME: {event:?}"),
                // Retried by the state itself, with a growing delay.
                Err(err) => tracing::error!(%domains, staging, "ACME: {err}"),
            }
        }
    });

    Ok(Certificates {
        main: Arc::new(main),
        challenge: Some(challenge),
    })
}

/// Creates `dir` readable by its owner only, or checks that it already is: the
/// cache writes the account key and the certificate key with default modes.
fn private_directory(dir: &Path) -> Result<(), AcmeError> {
    let shown = || dir.display().to_string();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|source| AcmeError::CreateCache {
                path: shown(),
                source,
            })?;
        let mode = std::fs::metadata(dir)
            .map_err(|source| AcmeError::CreateCache {
                path: shown(),
                source,
            })?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err(AcmeError::OpenCache(shown()));
        }
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir).map_err(|source| AcmeError::CreateCache {
        path: shown(),
        source,
    })?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::{http::tls::temp_file, hue::testing::closed_port_url};

    fn settings(cache: &Path) -> AcmeSettings {
        AcmeSettings {
            domains: vec!["hue.example.org".to_owned()],
            contact: None,
            cache: cache.to_owned(),
            staging: true,
        }
    }

    #[test]
    fn creates_a_private_cache_directory() {
        let cache = temp_file("unused", "").with_file_name("acme");
        private_directory(&cache).unwrap();
        let mode = std::fs::metadata(&cache).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[tokio::test]
    async fn refuses_a_cache_directory_open_to_others() {
        let cache = temp_file("unused", "").with_file_name("acme");
        std::fs::create_dir(&cache).unwrap();
        std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = certificates_from(&settings(&cache), &closed_port_url())
            .err()
            .unwrap();
        assert!(err.to_string().contains("chmod 700"), "{err}");
    }

    #[tokio::test]
    async fn serves_http_and_answers_validations_separately() {
        let cache = temp_file("unused", "").with_file_name("acme");
        // Nothing answers there: the background task fails and retries later.
        let certificates = certificates_from(&settings(&cache), &closed_port_url()).unwrap();
        assert_eq!(certificates.main.alpn_protocols, [b"http/1.1".to_vec()]);
        let challenge = certificates.challenge.unwrap();
        assert!(challenge.alpn_protocols.contains(&b"acme-tls/1".to_vec()));
    }
}
