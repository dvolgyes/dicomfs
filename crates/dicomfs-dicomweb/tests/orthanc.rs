//! The backend contract against a real Orthanc server. Needs Docker; runs in the `it` profile.

use std::time::Duration;

use dicomfs_core::{Backend, BackendError, StudyQuery};
use dicomfs_dicomweb::{Auth, Config, DicomWeb};
use dicomfs_testkit::{
    Archive, contract, fixture,
    orthanc::{Options, Orthanc},
};

fn dicomweb(server: &Orthanc, auth: Option<Auth>) -> DicomWeb {
    DicomWeb::new(Config {
        url: server.dicomweb().parse().expect("URL"),
        auth,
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
    let b = dicomweb(&server, None);
    contract::run(&b, &Archive::standard(), contract::Fidelity::Bytes).await;
}

#[tokio::test]
async fn it_orthanc_with_basic_authentication_needs_the_password() {
    let options = Options {
        user: Some(("alice", "s3cret £")),
        ..Options::default()
    };
    let server = Orthanc::start_with(&fixture::standard(), options).await;
    let basic = |user, password| Some(Auth::basic(user, password).expect("valid"));
    let b = dicomweb(&server, basic("alice", "s3cret £"));
    contract::run(&b, &Archive::standard(), contract::Fidelity::Bytes).await;
    for (n, auth) in [None, basic("alice", "wrong"), basic("bob", "s3cret £")]
        .into_iter()
        .enumerate()
    {
        let r = dicomweb(&server, auth).studies(&StudyQuery::all(10)).await;
        assert!(
            matches!(r, Err(BackendError::Unauthorized)),
            "case {n}: {r:?}"
        );
    }
}
