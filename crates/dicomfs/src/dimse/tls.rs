//! TLS for associations (PS3.15 Annex B): rustls with the aws-lc-rs provider, its default
//! protocol versions and cipher suites, and a check of the server certificate against the
//! system roots and the given extra roots.

use std::{fmt, sync::Arc};

use rustls::{
    ClientConfig,
    crypto::aws_lc_rs,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject},
};
use rustls_platform_verifier::Verifier;

use crate::dimse::{ConfigError, Tls};

/// The TLS client settings of one peer.
#[derive(Clone)]
pub(crate) struct Connector {
    pub(crate) config: Arc<ClientConfig>,
    /// Name that the server certificate must hold.
    pub(crate) name: String,
}

impl fmt::Debug for Connector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connector")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl Connector {
    pub(crate) fn new(host: &str, tls: &Tls) -> Result<Self, ConfigError> {
        ServerName::try_from(host).map_err(|_| ConfigError::ServerName)?;
        let provider = Arc::new(aws_lc_rs::default_provider());
        let roots = match &tls.ca {
            Some(pem) => {
                let roots = CertificateDer::pem_slice_iter(pem)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| ConfigError::Ca)?;
                if roots.is_empty() {
                    return Err(ConfigError::Ca);
                }
                roots
            }
            None => Vec::new(),
        };
        let verifier = Verifier::new_with_extra_roots(roots, provider.clone())
            .map_err(|e| ConfigError::Tls(e.to_string()))?;
        let builder = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| ConfigError::Tls(e.to_string()))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier));
        let config = match &tls.client_cert {
            Some(c) => {
                let chain = CertificateDer::pem_slice_iter(c.chain())
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| ConfigError::ClientCert)?;
                let key =
                    PrivateKeyDer::from_pem_slice(c.key()).map_err(|_| ConfigError::ClientCert)?;
                builder
                    .with_client_auth_cert(chain, key)
                    .map_err(|_| ConfigError::ClientCert)?
            }
            None => builder.with_no_client_auth(),
        };
        Ok(Self {
            config: Arc::new(config),
            name: host.to_owned(),
        })
    }
}
