//! Certificate checks of the DICOMweb client against a local HTTPS server.

use std::{sync::Arc, time::Duration};

use dicomfs::dicomweb::{Config, ConfigError, DicomWeb};
use dicomfs::domain::{Backend, BackendError, ClientCert, StudyQuery};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        RootCertStore, ServerConfig,
        pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
        server::WebPkiClientVerifier,
    },
};

const ANSWER: &[u8] =
    b"HTTP/1.1 200 OK\r\nContent-Type: application/dicom+json\r\nContent-Length: 2\r\n\
      Connection: close\r\n\r\n[]";

/// A local server for `localhost`, and what clients need to know of it.
struct Server {
    port: u16,
    /// PEM certificate of the CA that signed the server certificate.
    ca: Vec<u8>,
    /// Client certificate that the same CA signed.
    client: ClientCert,
}

/// A server that answers every request with an empty search result. With `verify`, it
/// accepts only clients with a certificate that its CA signed.
async fn server(verify: bool) -> Server {
    let mut ca = CertificateParams::new(Vec::new()).expect("CA parameters");
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key = KeyPair::generate().expect("CA key");
    let ca_cert = ca.self_signed(&ca_key).expect("CA certificate");
    let issuer = Issuer::new(ca, ca_key);

    let key = KeyPair::generate().expect("server key");
    let cert = CertificateParams::new(vec!["localhost".into()])
        .expect("server parameters")
        .signed_by(&key, &issuer)
        .expect("server certificate");
    let client_key = KeyPair::generate().expect("client key");
    let client = CertificateParams::new(vec!["dicomfs".into()])
        .expect("client parameters")
        .signed_by(&client_key, &issuer)
        .expect("client certificate");
    let builder = ServerConfig::builder();
    let builder = if verify {
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(ca_cert.der().to_vec()))
            .expect("client CA");
        builder.with_client_cert_verifier(
            WebPkiClientVerifier::builder(Arc::new(roots))
                .build()
                .expect("client verifier"),
        )
    } else {
        builder.with_no_client_auth()
    };
    let tls = builder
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
    Server {
        port,
        ca: ca_cert.pem().into_bytes(),
        client: ClientCert::new(
            client.pem().into_bytes(),
            client_key.serialize_pem().into_bytes(),
        ),
    }
}

/// A certificate that no CA of the tests signed.
fn stranger() -> ClientCert {
    let key = KeyPair::generate().expect("key");
    let cert = CertificateParams::new(vec!["stranger".into()])
        .expect("parameters")
        .self_signed(&key)
        .expect("certificate");
    ClientCert::new(cert.pem().into_bytes(), key.serialize_pem().into_bytes())
}

fn config(port: u16, ca: Option<Vec<u8>>) -> Config {
    Config {
        url: format!("https://localhost:{port}/dicom-web")
            .parse()
            .expect("URL"),
        auth: None,
        timeout: Duration::from_secs(5),
        max_listing_bytes: 1 << 20,
        allow_insecure_http: false,
        ca,
        client_cert: None,
    }
}

#[tokio::test]
async fn an_unknown_authority_is_refused_and_a_given_one_is_trusted() {
    let Server { port, ca, .. } = server(false).await;
    let q = StudyQuery::all(10);

    let untrusted = DicomWeb::new(config(port, None)).expect("client");
    let err = untrusted.studies(&q).await.expect_err("unknown CA");
    assert!(matches!(err, BackendError::Unavailable(_)), "{err:?}");

    let trusted = DicomWeb::new(config(port, Some(ca))).expect("client");
    let listing = trusted.studies(&q).await.expect("trusted CA");
    assert_eq!(listing.items, []);
}

#[tokio::test]
async fn a_server_that_asks_for_a_certificate_gets_one() {
    let s = server(true).await;
    let q = StudyQuery::all(10);
    let with = |c: Option<ClientCert>| {
        DicomWeb::new(Config {
            client_cert: c,
            ..config(s.port, Some(s.ca.clone()))
        })
        .expect("client")
    };

    for c in [None, Some(stranger())] {
        let err = with(c.clone()).studies(&q).await.expect_err("refused");
        assert!(
            matches!(err, BackendError::Unavailable(_)),
            "{c:?}: {err:?}"
        );
    }
    let listing = with(Some(s.client)).studies(&q).await.expect("accepted");
    assert_eq!(listing.items, []);
}

#[tokio::test]
async fn a_client_certificate_needs_its_own_key() {
    let s = server(false).await;
    let other = stranger();
    let chain = s.client.chain().to_vec();
    let key = s.client.key().to_vec();
    for (i, c) in [
        ClientCert::new(chain.clone(), other.key().to_vec()),
        ClientCert::new(chain.clone(), Vec::new()),
        ClientCert::new(Vec::new(), key.clone()),
        ClientCert::new(b"-----BEGIN CERTIFICATE-----\n!!\n".to_vec(), key),
    ]
    .into_iter()
    .enumerate()
    {
        let r = DicomWeb::new(Config {
            client_cert: Some(c.clone()),
            ..config(s.port, None)
        });
        assert!(
            matches!(r, Err(ConfigError::ClientCert)),
            "case {i}: {}",
            r.is_ok()
        );
    }
    let r = DicomWeb::new(Config {
        client_cert: Some(s.client),
        ..config(s.port, None)
    });
    assert!(r.is_ok(), "{r:?}");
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
