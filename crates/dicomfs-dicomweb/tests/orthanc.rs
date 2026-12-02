//! The backend contract against a real Orthanc server. Needs Docker; runs in the `it` profile.

use std::time::Duration;

use dicomfs_dicomweb::{Config, DicomWeb};
use dicomfs_testkit::{Archive, contract, fixture, orthanc::Orthanc};

#[tokio::test]
async fn it_orthanc_meets_the_contract() {
    let server = Orthanc::start(&fixture::standard()).await;
    let b = DicomWeb::new(Config {
        url: server.dicomweb().parse().expect("URL"),
        auth: None,
        timeout: Duration::from_secs(30),
        max_listing_bytes: 64 << 20,
        allow_insecure_http: false,
        ca: None,
        client_cert: None,
    })
    .expect("loopback http is allowed");
    contract::run(&b, &Archive::standard(), contract::Fidelity::Bytes).await;
}
