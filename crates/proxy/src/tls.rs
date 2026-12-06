use std::{fs::File, io::BufReader, path::Path, sync::Arc};

use tokio_rustls::TlsAcceptor;

pub(crate) type Error = std::io::Error;

pub(crate) fn acceptor(cert: &Path, key: &Path) -> Result<TlsAcceptor, Error> {
    let open = |path: &Path| {
        File::open(path).map(BufReader::new).map_err(|error| {
            Error::new(
                error.kind(),
                format!("cannot read TLS file {}", path.display()),
            )
        })
    };
    let invalid = |path: &Path| {
        Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid TLS file {}", path.display()),
        )
    };
    let certs = rustls_pemfile::certs(&mut open(cert)?)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| invalid(cert))?;
    if certs.is_empty() {
        return Err(invalid(cert));
    }
    let private_key = rustls_pemfile::private_key(&mut open(key)?)
        .map_err(|_| invalid(key))?
        .ok_or_else(|| invalid(key))?;
    let invalid_pair = || {
        Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "invalid TLS certificate/key pair {} and {}",
                cert.display(),
                key.display()
            ),
        )
    };
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    #[allow(deprecated)]
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| invalid_pair())?
        .with_no_client_auth()
        .with_single_cert(certs, private_key)
        .map_err(|_| invalid_pair())?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}
