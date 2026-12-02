//! The DIMSE backend against a real Orthanc server. Needs Docker; runs in the `it` profile.

use std::time::Duration;

use dicomfs_core::{Backend, PatientQuery, StudyQuery};
use dicomfs_dicomweb::DicomWeb;
use dicomfs_dimse::{Config, Dimse};
use dicomfs_testkit::{
    Archive, contract, fixture,
    orthanc::{AE_TITLE, Orthanc},
};

fn dimse(server: &Orthanc) -> Dimse {
    let (host, port) = server.dimse();
    Dimse::new(Config {
        host,
        port,
        called: AE_TITLE.into(),
        calling: "DICOMFS".into(),
        timeout: Duration::from_secs(30),
        max_listing_bytes: 64 << 20,
        keep: dicomfs_dimse::KEEP,
        tls: None,
        identity: None,
        allow_insecure: false,
    })
    .expect("valid configuration")
}

fn dicomweb(server: &Orthanc) -> DicomWeb {
    DicomWeb::new(dicomfs_dicomweb::Config {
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
