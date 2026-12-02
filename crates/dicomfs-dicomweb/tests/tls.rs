//! Certificate checks of the DICOMweb client against a local HTTPS server.

use std::{sync::Arc, time::Duration};

use dicomfs_core::{Backend, BackendError, StudyQuery};
use dicomfs_dicomweb::{Config, ConfigError, DicomWeb};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig,
        pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer},
    },
};

const ANSWER: &[u8] =
    b"HTTP/1.1 200 OK\r\nContent-Type: application/dicom+json\r\nContent-Length: 2\r\n\
      Connection: close\r\n\r\n[]";

/// A CA in PEM, and a server for `localhost` with a certificate that this CA signed. The
/// server answers every request with an empty search result.
async fn server() -> (Vec<u8>, u16) {
    let mut ca = CertificateParams::new(Vec::new()).expect("CA parameters");
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key = KeyPair::generate().expect("CA key");
    let ca_pem = ca.self_signed(&ca_key).expect("CA certificate").pem();
    let issuer = Issuer::new(ca, ca_key);

    let key = KeyPair::generate().expect("server key");
    let cert = CertificateParams::new(vec!["localhost".into()])
        .expect("server parameters")
        .signed_by(&key, &issuer)
        .expect("server certificate");
    let tls = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .expect("server TLS");
    let acceptor = TlsAcceptor::from(Arc::new(tls));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("address").port();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut s) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut req = Vec::new();
                let mut buf = [0; 4096];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = s.write_all(ANSWER).await;
                let _ = s.shutdown().await;
            });
        }
    });
    (ca_pem.into_bytes(), port)
}

fn config(port: u16, ca: Option<Vec<u8>>) -> Config {
    Config {
        url: format!("https://localhost:{port}/dicom-web")
            .parse()
            .expect("URL"),
        token: None,
        timeout: Duration::from_secs(5),
        max_listing_bytes: 1 << 20,
        allow_insecure_http: false,
        ca,
    }
}

#[tokio::test]
async fn an_unknown_authority_is_refused_and_a_given_one_is_trusted() {
    let (ca, port) = server().await;
    let q = StudyQuery::all(10);

    let untrusted = DicomWeb::new(config(port, None)).expect("client");
    let err = untrusted.studies(&q).await.expect_err("unknown CA");
    assert!(matches!(err, BackendError::Unavailable(_)), "{err:?}");

    let trusted = DicomWeb::new(config(port, Some(ca))).expect("client");
    let listing = trusted.studies(&q).await.expect("trusted CA");
    assert_eq!(listing.items, []);
}

#[test]
fn a_ca_file_without_certificates_is_refused() {
    for pem in [
        &b""[..],
        b"not a certificate",
        b"-----BEGIN CERTIFICATE-----\n!!\n",
    ] {
        assert!(
            matches!(
                DicomWeb::new(config(1, Some(pem.to_vec()))),
                Err(ConfigError::Ca)
            ),
            "{pem:?}"
        );
    }
}
