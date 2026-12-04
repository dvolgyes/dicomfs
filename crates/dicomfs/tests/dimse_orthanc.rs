//! The DIMSE backend against a real Orthanc server. Needs Docker; runs in the `it` profile.

use std::time::Duration;

use dicomfs::dicomweb::DicomWeb;
use dicomfs::dimse::{Config, Dimse, Identity, Tls};
use dicomfs::domain::{Backend, BackendError, ClientCert, PatientQuery, StudyQuery};
use dicomfs::testkit::{Archive, contract, fixture};
use dicomfs_harness::orthanc::{AE_TITLE, Options, Orthanc, Pki};

fn dimse(server: &Orthanc) -> Dimse {
    Dimse::new(config(server)).expect("valid configuration")
}

fn config(server: &Orthanc) -> Config {
    let (host, port) = server.dimse();
    Config {
        host,
        port,
        called: AE_TITLE.into(),
        calling: "DICOMFS".into(),
        timeout: Duration::from_secs(30),
        max_listing_bytes: 64 << 20,
        keep: dicomfs::dimse::KEEP,
        tls: None,
        identity: None,
        allow_insecure: false,
    }
}

fn dicomweb(server: &Orthanc) -> DicomWeb {
    DicomWeb::new(dicomfs::dicomweb::Config {
        url: server.dicomweb().parse().expect("URL"),
        auth: None,
        timeout: Duration::from_secs(30),
        max_listing_bytes: 64 << 20,
        allow_insecure_http: false,
        ca: None,
        client_cert: None,
    })
    .expect("loopback http is allowed")
}

#[tokio::test]
async fn it_orthanc_meets_the_contract() {
    let server = Orthanc::start(&fixture::standard()).await;
    contract::run(
        &dimse(&server),
        &Archive::standard(),
        contract::Fidelity::DataSet,
    )
    .await;
}

#[tokio::test]
async fn it_dimse_and_dicomweb_show_the_same_archive() {
    let server = Orthanc::start(&fixture::standard()).await;
    let (dimse, web) = (dimse(&server), dicomweb(&server));

    let q = PatientQuery { limit: 10_000 };
    assert_eq!(
        dimse.patients(&q).await.expect("DIMSE").items,
        web.patients(&q).await.expect("DICOMweb").items
    );
    let q = StudyQuery::all(10_000);
    let mut studies = dimse.studies(&q).await.expect("DIMSE").items;
    let mut other = web.studies(&q).await.expect("DICOMweb").items;
    studies.sort_by(|a, b| a.uid.cmp(&b.uid));
    other.sort_by(|a, b| a.uid.cmp(&b.uid));
    assert_eq!(studies, other);
    assert_ne!(studies.len(), 0);

    let mut fetched = 0;
    for study in &studies {
        let mut series = dimse.series(&study.uid).await.expect("DIMSE");
        let mut other = web.series(&study.uid).await.expect("DICOMweb");
        series.sort_by(|a, b| a.uid.cmp(&b.uid));
        other.sort_by(|a, b| a.uid.cmp(&b.uid));
        assert_eq!(series, other);
        for s in &series {
            let mut instances = dimse.instances(&study.uid, &s.uid).await.expect("DIMSE");
            let mut other = web.instances(&study.uid, &s.uid).await.expect("DICOMweb");
            instances.sort_by(|a, b| a.key.instance.cmp(&b.key.instance));
            other.sort_by(|a, b| a.key.instance.cmp(&b.key.instance));
            assert_eq!(instances, other);
            for i in &instances {
                let (mut ours, mut theirs) = (Vec::new(), Vec::new());
                dimse.fetch(&i.key, &mut ours).await.expect("DIMSE fetch");
                web.fetch(&i.key, &mut theirs)
                    .await
                    .expect("DICOMweb fetch");
                assert!(
                    contract::same_data_set(&ours, &theirs),
                    "data set of {}",
                    i.key.instance
                );
                fetched += 1;
            }
        }
    }
    assert_eq!(fetched, Archive::standard().keys().len());
}

fn tls(pki: &Pki, cert: Option<(&str, &str)>) -> Tls {
    Tls {
        ca: Some(pki.ca.clone().into_bytes()),
        client_cert: cert.map(|(c, k)| ClientCert::new(c.into(), k.into())),
    }
}

/// Orthanc ignores the user identity; the test shows that sending one does no harm.
#[tokio::test]
async fn it_orthanc_over_dicom_tls_meets_the_contract() {
    let pki = Pki::generate();
    let options = Options {
        tls: Some(&pki),
        ..Options::default()
    };
    let server = Orthanc::start_with(&fixture::standard(), options).await;
    let client = Some((pki.client_cert.as_str(), pki.client_key.as_str()));
    let b = Dimse::new(Config {
        tls: Some(tls(&pki, client)),
        identity: Some(Identity::Password {
            user: "alice".into(),
            password: "s3cret".into(),
        }),
        ..config(&server)
    })
    .expect("valid configuration");
    contract::run(&b, &Archive::standard(), contract::Fidelity::DataSet).await;

    let stranger = Pki::generate();
    let strange = Some((stranger.client_cert.as_str(), stranger.client_key.as_str()));
    let cases = [
        None,
        Some(tls(&pki, None)),
        Some(tls(&pki, strange)),
        Some(tls(&stranger, client)),
    ];
    for (n, tls) in cases.into_iter().enumerate() {
        let b = Dimse::new(Config {
            tls,
            ..config(&server)
        })
        .expect("valid configuration");
        let r = b.studies(&StudyQuery::all(10)).await;
        assert!(
            matches!(r, Err(BackendError::Unavailable(_))),
            "case {n}: {r:?}"
        );
    }
}

/// The largest identity that dicomfs sends makes an association request much larger than
/// the largest PDU of Orthanc, 16 KiB.
#[tokio::test]
async fn it_orthanc_accepts_the_longest_identity() {
    let server = Orthanc::start(&fixture::standard()).await;
    for n in [16_000, 65_000] {
        let b = Dimse::new(Config {
            identity: Some(Identity::Jwt("a".repeat(n))),
            ..config(&server)
        })
        .expect("valid configuration");
        let r = b.studies(&StudyQuery::all(10)).await;
        assert_eq!(
            r.expect("studies").items.len(),
            Archive::standard().studies().len(),
            "{n} bytes"
        );
    }
}
