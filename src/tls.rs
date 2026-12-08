//! TLS setup: load a certificate from disk, or create and keep a self-signed one.

use std::{
    env, fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ECDSA_P256_SHA256};
use rustls_pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use time::{Duration, OffsetDateTime};
use tokio_rustls::{
    rustls::{crypto::CryptoProvider, ServerConfig},
    TlsAcceptor,
};

pub const DEFAULT_CERT_FILE: &str = "/data/cert.pem";
pub const DEFAULT_KEY_FILE: &str = "/data/key.pem";

const SELF_SIGNED_VALID_DAYS: i64 = 3650;
const SELF_SIGNED_NAMES: [&str; 3] = ["localhost", "127.0.0.1", "in-lan"];

/// Where the certificate in use came from, for the startup message.
pub enum Source {
    Loaded(PathBuf),
    Generated(PathBuf),
    InMemory,
}

pub struct Tls {
    pub acceptor: TlsAcceptor,
    pub source: Source,
}

/// rustls marks the ring provider deprecated because it lacks post-quantum key
/// exchange. That does not matter for a LAN probe, and ring builds without cmake,
/// which keeps the multi-arch Docker build simple.
#[allow(deprecated)]
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(tokio_rustls::rustls::crypto::ring::default_provider())
}

/// Reads `TLS_CERT_FILE` / `TLS_KEY_FILE` and prepares the TLS acceptor.
pub fn from_env() -> Result<Tls, String> {
    let cert = env::var("TLS_CERT_FILE").ok().filter(|v| !v.is_empty());
    let key = env::var("TLS_KEY_FILE").ok().filter(|v| !v.is_empty());
    setup(
        cert,
        key,
        Path::new(DEFAULT_CERT_FILE),
        Path::new(DEFAULT_KEY_FILE),
    )
}

/// - Both variables set: load those files; they must exist.
/// - Neither set: load the default files if both exist, otherwise create a
///   self-signed pair there (or keep it in memory if the directory is not writable).
/// - Only one variable set, or only one default file present: configuration error.
fn setup(
    cert_env: Option<String>,
    key_env: Option<String>,
    default_cert: &Path,
    default_key: &Path,
) -> Result<Tls, String> {
    match (cert_env, key_env) {
        (Some(cert), Some(key)) => load(Path::new(&cert), Path::new(&key)),
        (None, None) => match (default_cert.exists(), default_key.exists()) {
            (true, true) => load(default_cert, default_key),
            (false, false) => generate(default_cert, default_key),
            _ => Err(format!(
                "found only one of {} and {}; provide both files, or remove the remaining one to get a new self-signed certificate",
                default_cert.display(),
                default_key.display()
            )),
        },
        _ => Err("TLS_CERT_FILE and TLS_KEY_FILE must be set together".into()),
    }
}

fn load(cert_path: &Path, key_path: &Path) -> Result<Tls, String> {
    let read = |path: &Path| {
        fs::read(path).map_err(|error| format!("could not read {}: {error}", path.display()))
    };
    let acceptor = acceptor_from_pem(&read(cert_path)?, &read(key_path)?)
        .map_err(|error| format!("{error} ({} / {})", cert_path.display(), key_path.display()))?;
    Ok(Tls {
        acceptor,
        source: Source::Loaded(cert_path.to_path_buf()),
    })
}

fn generate(cert_path: &Path, key_path: &Path) -> Result<Tls, String> {
    let (cert_pem, key_pem) = self_signed()?;
    let acceptor = acceptor_from_pem(cert_pem.as_bytes(), key_pem.as_bytes())?;

    let source = match write_pair(cert_path, key_path, &cert_pem, &key_pem) {
        Ok(()) => Source::Generated(cert_path.to_path_buf()),
        Err(error) => {
            eprintln!(
                "Warning: could not save the self-signed certificate to {}: {error}. \
                 Using an in-memory certificate that changes on every restart.",
                cert_path.display()
            );
            Source::InMemory
        }
    };
    Ok(Tls { acceptor, source })
}

/// Creates a self-signed ECDSA P-256 certificate valid for ten years.
/// Returns `(certificate PEM, private key PEM)`.
pub fn self_signed() -> Result<(String, String), String> {
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .map_err(|error| format!("could not create a key: {error}"))?;

    let names: Vec<String> = SELF_SIGNED_NAMES
        .iter()
        .map(|name| name.to_string())
        .collect();
    let mut params = CertificateParams::new(names)
        .map_err(|error| format!("invalid certificate names: {error}"))?;
    params.distinguished_name = DistinguishedName::new();
    params.distinguished_name.push(DnType::CommonName, "in-lan");
    let now = OffsetDateTime::now_utc();
    params.not_before = now - Duration::days(1);
    params.not_after = now + Duration::days(SELF_SIGNED_VALID_DAYS);

    let cert = params
        .self_signed(&key)
        .map_err(|error| format!("could not sign the certificate: {error}"))?;
    Ok((cert.pem(), key.serialize_pem()))
}

pub fn acceptor_from_pem(cert_pem: &[u8], key_pem: &[u8]) -> Result<TlsAcceptor, String> {
    let certs = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("invalid certificate file: {error}"))?;
    if certs.is_empty() {
        return Err("the certificate file contains no certificate".into());
    }
    let key = PrivateKeyDer::from_pem_slice(key_pem)
        .map_err(|error| format!("invalid private key file: {error}"))?;

    let mut config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("TLS setup failed: {error}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|error| format!("certificate and key do not work together: {error}"))?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// Writes the key, then the certificate. If either write fails, nothing is left
/// behind, so the next start does not see a half-written pair.
fn write_pair(cert_path: &Path, key_path: &Path, cert_pem: &str, key_pem: &str) -> io::Result<()> {
    write_file(key_path, key_pem)?;
    if let Err(error) = write_file(cert_path, cert_pem) {
        let _ = fs::remove_file(key_path);
        return Err(error);
    }
    Ok(())
}

fn write_file(path: &Path, contents: &str) -> io::Result<()> {
    let result = fs::write(path, contents).and_then(|()| set_readable(path));
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

/// 0644: readable by everyone, so the files are easy to copy or replace on a NAS.
#[cfg(unix)]
fn set_readable(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o644))
}

#[cfg(not(unix))]
fn set_readable(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{setup, Source};
    use std::{fs, path::PathBuf};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("in-lan-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn creates_then_reuses_self_signed_pair() {
        let dir = temp_dir("reuse");
        let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));

        let first = setup(None, None, &cert, &key).unwrap();
        assert!(matches!(first.source, Source::Generated(_)));
        let saved = fs::read(&cert).unwrap();

        let second = setup(None, None, &cert, &key).unwrap();
        assert!(matches!(second.source, Source::Loaded(_)));
        assert_eq!(fs::read(&cert).unwrap(), saved);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unwritable_directory_falls_back_to_memory() {
        let dir = temp_dir("missing").join("does-not-exist");
        let tls = setup(None, None, &dir.join("cert.pem"), &dir.join("key.pem")).unwrap();
        assert!(matches!(tls.source, Source::InMemory));
    }

    #[test]
    fn one_default_file_is_an_error() {
        let dir = temp_dir("half");
        let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
        fs::write(&cert, "x").unwrap();
        assert!(setup(None, None, &cert, &key).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn one_variable_is_an_error() {
        let dir = temp_dir("env");
        let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
        assert!(setup(Some("/x/cert.pem".into()), None, &cert, &key).is_err());
        assert!(setup(None, Some("/x/key.pem".into()), &cert, &key).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn explicit_files_must_exist() {
        let dir = temp_dir("explicit");
        let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
        let missing = Some(dir.join("nope.pem").display().to_string());
        assert!(setup(missing.clone(), missing, &cert, &key).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
