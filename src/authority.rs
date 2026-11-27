//! Persistent project authority. Loading/key generation is performed by the project worker.
use std::{
    collections::HashMap,
    io,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_rustls::{
    TlsAcceptor, TlsConnector,
    rustls::{
        self,
        pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName},
    },
};
pub struct Authority {
    issuer: rcgen::Issuer<'static, rcgen::KeyPair>,
    pub certificate: CertificateDer<'static>,
    /// Base64 SHA-256 of the CA public key, for Chromium's `--ignore-certificate-errors-spki-list`.
    pub spki: String,
    leaves: Mutex<HashMap<String, Arc<rustls::ServerConfig>>>,
    connector: TlsConnector,
}
impl std::fmt::Debug for Authority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Authority").finish_non_exhaustive()
    }
}
fn error(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}
fn client_config(roots: rustls::RootCertStore) -> io::Result<rustls::ClientConfig> {
    Ok(rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(error)?
    .with_root_certificates(roots)
    .with_no_client_auth())
}
fn public_roots() -> rustls::RootCertStore {
    rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    }
}
async fn connect_logged(
    connector: &TlsConnector,
    host: &str,
    stream: tokio::net::TcpStream,
    deadline: Duration,
) -> io::Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> {
    let started = std::time::Instant::now();
    tracing::debug!(%host,peer=?stream.peer_addr(),budget_ms=deadline.as_millis(),"upstream TLS handshake started");
    let name = ServerName::try_from(host.to_owned()).map_err(error)?;
    let result = tokio::time::timeout(deadline, connector.connect(name, stream)).await;
    match &result {
        Ok(Ok(stream)) => {
            tracing::debug!(%host,elapsed_ms=started.elapsed().as_millis(),alpn=?stream.get_ref().1.alpn_protocol().map(String::from_utf8_lossy),version=?stream.get_ref().1.protocol_version(),cipher=?stream.get_ref().1.negotiated_cipher_suite(),"upstream TLS handshake completed")
        }
        Ok(Err(error)) => {
            tracing::warn!(%host,elapsed_ms=started.elapsed().as_millis(),error_kind=?error.kind(),%error,error_debug=?error,"upstream TLS handshake failed")
        }
        Err(error) => {
            tracing::warn!(%host,elapsed_ms=started.elapsed().as_millis(),%error,"upstream TLS handshake timed out")
        }
    }
    result
        .map_err(|error| {
            crate::proxy::phase_error("Upstream TLS handshake timeout", host, error.into())
        })?
        .map_err(|error| crate::proxy::phase_error("Upstream TLS handshake", host, error))
}
impl Authority {
    pub fn open(path: &Path) -> io::Result<Self> {
        let key_path = path.join("ca.key.pem");
        let cert_path = path.join("ca.der");
        let (issuer, certificate) = if key_path.exists() || cert_path.exists() {
            let key =
                rcgen::KeyPair::from_pem(&std::fs::read_to_string(key_path)?).map_err(error)?;
            let der = CertificateDer::from(std::fs::read(cert_path)?);
            (
                rcgen::Issuer::from_ca_cert_der(&der, key).map_err(error)?,
                der,
            )
        } else {
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).map_err(error)?;
            params.not_before = time::OffsetDateTime::now_utc() - time::Duration::minutes(5);
            params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(3650);
            params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
            params
                .distinguished_name
                .push(rcgen::DnType::CommonName, "HTTPied project CA");
            params.key_usages = vec![
                rcgen::KeyUsagePurpose::KeyCertSign,
                rcgen::KeyUsagePurpose::CrlSign,
            ];
            let key = rcgen::KeyPair::generate().map_err(error)?;
            let certificate = params.self_signed(&key).map_err(error)?;
            use std::io::Write;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options
                .open(&key_path)?
                .write_all(key.serialize_pem().as_bytes())?;
            std::fs::write(&cert_path, certificate.der())?;
            std::fs::write(path.join("ca.pem"), certificate.pem())?;
            (rcgen::Issuer::new(params, key), certificate.der().clone())
        };
        Self::with_roots(issuer, certificate, public_roots())
    }
    pub fn with_roots(
        issuer: rcgen::Issuer<'static, rcgen::KeyPair>,
        certificate: CertificateDer<'static>,
        roots: rustls::RootCertStore,
    ) -> io::Result<Self> {
        use base64::Engine;
        use rcgen::PublicKeyData;
        use sha2::Digest;
        let mut config = client_config(roots)?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self {
            spki: base64::engine::general_purpose::STANDARD
                .encode(sha2::Sha256::digest(issuer.key().subject_public_key_info())),
            issuer,
            certificate,
            leaves: Mutex::new(HashMap::new()),
            connector: TlsConnector::from(Arc::new(config)),
        })
    }
    pub async fn acceptor(self: &Arc<Self>, host: String) -> io::Result<TlsAcceptor> {
        let authority = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut cache = authority.leaves.lock().map_err(error)?;
            if let Some(config) = cache.get(&host) {
                return Ok(TlsAcceptor::from(config.clone()));
            }
            let mut params = rcgen::CertificateParams::new(vec![host.clone()]).map_err(error)?;
            params.not_before = time::OffsetDateTime::now_utc() - time::Duration::minutes(5);
            params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(7);
            params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
            let key = rcgen::KeyPair::generate().map_err(error)?;
            let leaf = params.signed_by(&key, &authority.issuer).map_err(error)?;
            let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .map_err(error)?
            .with_no_client_auth()
            // The CA travels in the chain so Chromium can match its pinned public key.
            .with_single_cert(
                vec![leaf.der().clone(), authority.certificate.clone()],
                PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            )
            .map_err(error)?;
            config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
            let config = Arc::new(config);
            if cache.len() >= 128 {
                cache.clear();
            }
            cache.insert(host, config.clone());
            Ok(TlsAcceptor::from(config))
        })
        .await
        .map_err(error)?
    }
    pub async fn connect(
        &self,
        host: &str,
        stream: tokio::net::TcpStream,
        deadline: Duration,
    ) -> io::Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> {
        connect_logged(&self.connector, host, stream, deadline).await
    }
    pub async fn connect_public(
        host: &str,
        stream: tokio::net::TcpStream,
        deadline: Duration,
    ) -> io::Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> {
        static CONNECTOR: std::sync::OnceLock<TlsConnector> = std::sync::OnceLock::new();
        let connector = CONNECTOR.get_or_init(|| {
            TlsConnector::from(Arc::new(
                client_config(public_roots()).expect("ring supports TLS 1.2/1.3"),
            ))
        });
        connect_logged(connector, host, stream, deadline).await
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn spki_pin_hashes_the_ca_certificates_public_key_and_survives_reopen() {
        use base64::Engine;
        use rcgen::PublicKeyData;
        use sha2::Digest;
        let dir = std::env::temp_dir().join(format!("httpied-spki-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let created = super::Authority::open(&dir).unwrap();
        let spki = created.issuer.key().subject_public_key_info();
        // Chromium hashes the SubjectPublicKeyInfo exactly as it appears in the certificate.
        assert!(created.certificate.windows(spki.len()).any(|w| w == spki));
        let pin = base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(&spki));
        assert_eq!(created.spki, pin);
        assert_eq!(super::Authority::open(&dir).unwrap().spki, pin);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
