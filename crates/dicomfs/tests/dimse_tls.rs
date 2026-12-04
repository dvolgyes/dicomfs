//! TLS of the DIMSE backend against the scripted server.

#[allow(
    dead_code,
    reason = "these tests use only a part of the scripted server"
)]
mod scp;

use std::{sync::Arc, time::Duration};

use dicom_core::VR;
use dicom_dictionary_std::{tags, uids};
use dicom_object::{FileMetaTableBuilder, InMemDicomObject};
use dicom_transfer_syntax_registry::entries;
use dicomfs::dimse::{Config, ConfigError, Dimse, Tls};
use dicomfs::domain::{Backend, BackendError, ClientCert, Item, StudyQuery, Upload, validate};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use rustls::{
    RootCertStore, ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
    server::WebPkiClientVerifier,
};
use scp::{AE_TITLE, Plan, Scp, Then, el};

const STUDY: &str = "1.2.826.0.1.1";

/// TLS settings of a server for `localhost`, and what clients need to know of it.
struct Pki {
    server: Arc<ServerConfig>,
    /// PEM certificate of the CA that signed the server certificate.
    ca: Vec<u8>,
    /// Client certificate that the same CA signed.
    client: ClientCert,
}

/// With `verify`, the server accepts only clients with a certificate that its CA signed.
fn pki(verify: bool) -> Pki {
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
    let server = builder
        .with_single_cert(
            vec![cert.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .expect("server TLS");
    Pki {
        server: Arc::new(server),
        ca: ca_cert.pem().into_bytes(),
        client: ClientCert::new(
            client.pem().into_bytes(),
            client_key.serialize_pem().into_bytes(),
        ),
    }
}

/// A self-signed client certificate that no server trusts.
fn stranger() -> ClientCert {
    let key = KeyPair::generate().expect("key");
    let cert = CertificateParams::new(vec!["stranger".into()])
        .expect("parameters")
        .self_signed(&key)
        .expect("certificate");
    ClientCert::new(cert.pem().into_bytes(), key.serialize_pem().into_bytes())
}

async fn start(pki: &Pki, plan: Plan) -> Scp {
    Scp::start(Plan {
        tls: Some(pki.server.clone()),
        ..plan
    })
    .await
}

fn config(scp: &Scp, host: &str, tls: Tls) -> Config {
    Config {
        host: host.into(),
        port: scp.addr.port(),
        called: AE_TITLE.into(),
        calling: "DICOMFS".into(),
        timeout: Duration::from_secs(5),
        max_listing_bytes: 1 << 20,
        keep: Duration::from_secs(5),
        tls: Some(tls),
        identity: None,
        allow_insecure: false,
    }
}

fn trusting(pki: &Pki, client_cert: Option<ClientCert>) -> Tls {
    Tls {
        ca: Some(pki.ca.clone()),
        client_cert,
    }
}

fn study() -> InMemDicomObject {
    InMemDicomObject::from_element_iter([
        el(tags::STUDY_INSTANCE_UID, VR::UI, STUDY),
        el(tags::PATIENT_ID, VR::LO, "P1"),
    ])
}

async fn studies(scp: &Scp, host: &str, tls: Tls) -> Result<Vec<String>, BackendError> {
    let dimse = Dimse::new(config(scp, host, tls)).expect("valid configuration");
    let listing = dimse.studies(&StudyQuery::all(10)).await?;
    Ok(listing.items.iter().map(|s| s.uid.to_string()).collect())
}

fn refused(r: &Result<Vec<String>, BackendError>) -> bool {
    matches!(r, Err(BackendError::Unavailable(_)))
}

#[tokio::test]
async fn a_server_with_a_trusted_certificate_answers() {
    let pki = pki(false);
    let plan = Plan {
        matches: vec![study()],
        ..Plan::default()
    };
    let scp = start(&pki, plan).await;
    let found = studies(&scp, "localhost", trusting(&pki, None)).await;
    assert_eq!(found.expect("studies"), [STUDY]);
    assert_eq!(scp.requests().len(), 1);
}

#[tokio::test]
async fn an_unknown_or_wrongly_named_server_is_refused() {
    let pki = pki(false);
    let other = self::pki(false);
    let scp = start(&pki, Plan::default()).await;
    let cases = [
        ("localhost", Tls::default()),
        ("localhost", trusting(&other, None)),
        ("127.0.0.1", trusting(&pki, None)),
    ];
    for (n, (host, tls)) in cases.into_iter().enumerate() {
        let r = studies(&scp, host, tls).await;
        assert!(refused(&r), "case {n}: {r:?}");
    }
    assert_eq!(scp.associations().0, 0);
}

#[tokio::test]
async fn a_plain_association_to_a_tls_server_names_tls() {
    let pki = pki(false);
    let scp = start(&pki, Plan::default()).await;
    let plain = Config {
        tls: None,
        ..config(&scp, "localhost", Tls::default())
    };
    let r = Dimse::new(plain)
        .expect("valid configuration")
        .studies(&StudyQuery::all(10))
        .await;
    assert!(
        matches!(&r, Err(BackendError::Unavailable(m)) if m.contains("TLS")),
        "{r:?}"
    );
}

#[tokio::test]
async fn a_server_that_asks_for_a_certificate_gets_one() {
    let pki = pki(true);
    let scp = start(&pki, Plan::default()).await;
    for (n, cert) in [None, Some(stranger())].into_iter().enumerate() {
        let r = studies(&scp, "localhost", trusting(&pki, cert)).await;
        assert!(refused(&r), "case {n}: {r:?}");
    }
    assert_eq!(scp.associations().0, 0);
    let r = studies(&scp, "localhost", trusting(&pki, Some(pki.client.clone()))).await;
    assert_eq!(r.expect("studies"), Vec::<String>::new());
    assert_eq!(scp.associations().0, 1);
}

#[tokio::test]
async fn tls_settings_are_checked_before_any_connection() {
    let pki = pki(false);
    let scp = start(&pki, Plan::default()).await;
    let other = stranger();
    let chain = pki.client.chain().to_vec();
    let key = pki.client.key().to_vec();
    let cases = [
        (
            "localhost",
            Tls {
                ca: Some(Vec::new()),
                client_cert: None,
            },
            ConfigError::Ca,
        ),
        (
            "localhost",
            Tls {
                ca: Some(b"-----BEGIN CERTIFICATE-----\n!!\n-----END CERTIFICATE-----\n".to_vec()),
                client_cert: None,
            },
            ConfigError::Ca,
        ),
        (
            "localhost",
            trusting(
                &pki,
                Some(ClientCert::new(chain.clone(), other.key().to_vec())),
            ),
            ConfigError::ClientCert,
        ),
        (
            "localhost",
            trusting(&pki, Some(ClientCert::new(chain.clone(), Vec::new()))),
            ConfigError::ClientCert,
        ),
        (
            "localhost",
            trusting(&pki, Some(ClientCert::new(Vec::new(), key.clone()))),
            ConfigError::ClientCert,
        ),
        ("bad host", trusting(&pki, None), ConfigError::ServerName),
    ];
    for (n, (host, tls, error)) in cases.into_iter().enumerate() {
        let r = Dimse::new(config(&scp, host, tls)).map(|_| ());
        assert_eq!(r, Err(error), "case {n}");
    }
    let tls = trusting(&pki, Some(ClientCert::new(chain, key)));
    assert!(Dimse::new(config(&scp, "localhost", tls)).is_ok());
    assert_eq!(scp.associations().0, 0);
}

fn upload() -> (Vec<u8>, Item) {
    const INSTANCE: &str = "1.2.826.0.1.1.2.3";
    let o = InMemDicomObject::from_element_iter([
        el(tags::SOP_CLASS_UID, VR::UI, uids::CT_IMAGE_STORAGE),
        el(tags::SOP_INSTANCE_UID, VR::UI, INSTANCE),
        el(tags::STUDY_INSTANCE_UID, VR::UI, STUDY),
        el(tags::SERIES_INSTANCE_UID, VR::UI, "1.2.826.0.1.1.2"),
        el(tags::PATIENT_ID, VR::LO, "P1"),
    ]);
    let ts = entries::EXPLICIT_VR_LITTLE_ENDIAN.erased();
    let meta = FileMetaTableBuilder::new()
        .media_storage_sop_class_uid(uids::CT_IMAGE_STORAGE)
        .media_storage_sop_instance_uid(INSTANCE)
        .transfer_syntax(ts.uid())
        .implementation_class_uid("2.25.1")
        .build()
        .expect("meta group");
    let mut f = vec![0; 128];
    f.extend_from_slice(b"DICM");
    meta.write(&mut f).expect("meta group");
    o.write_dataset_with_ts(&mut f, &ts).expect("data set");
    let item = validate(std::io::Cursor::new(&f), u64::MAX).expect("a valid file");
    (f, item)
}

/// A store is never sent twice, so a store on a kept association that the server ended
/// would fail.
#[tokio::test]
async fn a_kept_tls_association_is_reused_only_while_the_server_keeps_it() {
    let pki = pki(false);
    let (f, item) = upload();
    for (then, associations) in [
        (Then::Serve, 1),
        (Then::Release, 2),
        (Then::Close, 2),
        (Then::AbortWithAnswer, 2),
    ] {
        let scp = start(
            &pki,
            Plan {
                then,
                ..Plan::default()
            },
        )
        .await;
        let dimse =
            Dimse::new(config(&scp, "localhost", trusting(&pki, None))).expect("configuration");
        for _ in 0..2 {
            dimse.store(&mut &f[..], &item).await.expect("stored");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(scp.associations().0, associations, "{then:?}");
        assert_eq!(scp.stores().len(), 2, "{then:?}");
    }
}
