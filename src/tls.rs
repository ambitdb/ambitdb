//! TLS for the network server: loading a certificate, and making a self-signed one for testing.
//!
//! The server takes a certificate chain and a private key in PEM files (`--tls-cert`,
//! `--tls-key`), as made by any certificate authority or by `ambitdb tls self-signed`.

use std::path::Path;
use std::sync::Arc;

use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::ServerConfig;

/// Builds the server's TLS settings from PEM files.
pub fn server_config(cert: &Path, key: &Path) -> Result<Arc<ServerConfig>, String> {
    let certs = read_certs(cert)?;
    let key = read_key(key)?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("the certificate and key do not work together: {e}"))?;
    Ok(Arc::new(config))
}

pub fn read_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>, String> {
    let pem = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let certs = rustls_pemfile::certs(&mut pem.as_slice())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if certs.is_empty() {
        return Err(format!("{} holds no certificate", path.display()));
    }
    Ok(certs)
}

fn read_key(path: &Path) -> Result<PrivateKeyDer<'static>, String> {
    let pem = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    rustls_pemfile::private_key(&mut pem.as_slice())
        .map_err(|e| format!("{}: {e}", path.display()))?
        .ok_or_else(|| format!("{} holds no private key", path.display()))
}

/// Writes `cert.pem` and `key.pem` into `dir`: a self-signed certificate for `hosts`, for
/// testing and for private networks. Clients must be told to trust `cert.pem`.
pub fn self_signed(dir: &Path, hosts: &[String]) -> Result<(), String> {
    let hosts = if hosts.is_empty() {
        vec!["localhost".to_string(), "127.0.0.1".to_string()]
    } else {
        hosts.to_vec()
    };
    let cert = rcgen::generate_simple_self_signed(hosts).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    for p in [&cert_path, &key_path] {
        if p.exists() {
            return Err(format!(
                "{} already exists; it was not replaced",
                p.display()
            ));
        }
    }
    std::fs::write(&cert_path, cert.cert.pem())
        .map_err(|e| format!("cannot write {}: {e}", cert_path.display()))?;
    std::fs::write(&key_path, cert.key_pair.serialize_pem())
        .map_err(|e| format!("cannot write {}: {e}", key_path.display()))?;
    crate::auth::restrict_permissions(&key_path);
    Ok(())
}
