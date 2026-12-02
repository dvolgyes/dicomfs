//! Client certificate for TLS connections to the server.

use std::fmt;

/// A PEM certificate chain and its PEM private key. `Debug` shows neither.
#[derive(Clone, PartialEq, Eq)]
pub struct ClientCert {
    chain: Vec<u8>,
    key: Vec<u8>,
}

impl ClientCert {
    pub fn new(chain: Vec<u8>, key: Vec<u8>) -> Self {
        Self { chain, key }
    }

    /// The certificate of the client first, then the certificates that sign it.
    pub fn chain(&self) -> &[u8] {
        &self.chain
    }

    pub fn key(&self) -> &[u8] {
        &self.key
    }
}

impl fmt::Debug for ClientCert {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClientCert(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_hides_the_key() {
        let c = ClientCert::new(b"chain".to_vec(), b"s3cret".to_vec());
        assert_eq!(format!("{c:?}"), "ClientCert(..)");
    }
}
