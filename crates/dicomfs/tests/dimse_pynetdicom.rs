//! User Identity Negotiation of the DIMSE backend against a pynetdicom server that checks
//! the identity. Needs Docker; runs in the `it` profile.

use std::time::Duration;

use dicomfs::dimse::{Config, Dimse, Identity, Tls};
use dicomfs::domain::{
    Backend, BackendError, ClientCert, StudyQuery, Upload, UploadError, validate,
};
use dicomfs::testkit::{Archive, contract, fixture};
use dicomfs_harness::{
    orthanc::Pki,
    pynetdicom::{AE_TITLE, Expect, Pynetdicom},
};

fn config(server: &Pynetdicom, identity: Option<Identity>) -> Config {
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
        identity,
        allow_insecure: false,
    }
}

fn password(user: &str, password: &str) -> Identity {
    Identity::Password {
        user: user.into(),
        password: password.into(),
    }
}

async fn studies(config: Config) -> Result<Vec<String>, BackendError> {
    let b = Dimse::new(config).expect("valid configuration");
    let mut uids: Vec<_> = b
        .studies(&StudyQuery::all(100))
        .await?
        .items
        .into_iter()
        .map(|s| s.uid.to_string())
        .collect();
    uids.sort();
    Ok(uids)
}

fn standard_studies() -> Vec<String> {
    let mut uids: Vec<_> = Archive::standard()
        .studies()
        .into_iter()
        .map(|s| s.uid.to_string())
        .collect();
    uids.sort();
    uids
}

fn rejected(r: &Result<Vec<String>, BackendError>) -> bool {
    matches!(r, Err(BackendError::Unavailable(m)) if m.contains("rejected"))
}

/// Every instance of the standard archive, through a backend with the right identity.
async fn walk(b: &Dimse) {
    let archive = Archive::standard();
    let mut fetched = 0;
    for study in archive.studies() {
        let mut series: Vec<_> = b
            .series(&study.uid)
            .await
            .expect("series")
            .into_iter()
            .map(|s| s.uid)
            .collect();
        let mut theirs: Vec<_> = archive
            .series(&study.uid)
            .into_iter()
            .map(|s| s.uid)
            .collect();
        series.sort();
        theirs.sort();
        assert_eq!(series, theirs, "series of {}", study.uid);
        for s in &series {
            for i in b.instances(&study.uid, s).await.expect("instances") {
                let mut ours = Vec::new();
                b.fetch(&i.key, &mut ours).await.expect("fetch");
                let theirs = archive.content(&i.key).expect("a known instance");
                assert!(
                    contract::same_data_set(&ours, &theirs),
                    "data set of {}",
                    i.key.instance
                );
                fetched += 1;
            }
        }
    }
    assert_eq!(fetched, archive.keys().len());
}

#[tokio::test]
async fn it_pynetdicom_checks_a_password() {
    let server = Pynetdicom::start(
        &fixture::standard(),
        Expect::Password("alice", "s3cret"),
        None,
    )
    .await;
    let b = Dimse::new(config(&server, Some(password("alice", "s3cret"))))
        .expect("valid configuration");
    walk(&b).await;
    assert_eq!(
        studies(config(&server, Some(password("alice", "s3cret"))))
            .await
            .expect("studies"),
        standard_studies()
    );

    let wrong = [
        Some(password("alice", "wrong")),
        Some(password("mallory", "s3cret")),
        Some(Identity::User("alice".into())),
        Some(Identity::Jwt("s3cret".into())),
    ];
    for (n, identity) in wrong.into_iter().enumerate() {
        let r = studies(config(&server, identity)).await;
        assert!(rejected(&r), "case {n}: {r:?}");
    }

    let r = studies(config(&server, None)).await;
    assert!(r.is_err(), "{r:?}");
    let log = server.log();
    assert!(log.contains("request service=find identity=False"), "{log}");
    assert_eq!(log.matches("verified=False").count(), 4, "{log}");
    assert!(
        log.contains("identity type=2 user=alice bytes=5 verified=True"),
        "{log}"
    );
}

#[tokio::test]
async fn it_pynetdicom_checks_a_user_name_and_a_token() {
    let token = format!("eyJhbGciOiJSUzI1NiJ9.{}.c2ln", "e".repeat(65_000 - 28));
    let cases = [
        (
            Expect::User("alice"),
            Identity::User("alice".into()),
            Identity::User("bob".into()),
        ),
        (
            Expect::Jwt("t0ken"),
            Identity::Jwt("t0ken".into()),
            Identity::Jwt("t0kem".into()),
        ),
        (
            Expect::Jwt(&token),
            Identity::Jwt(token.clone()),
            Identity::Jwt(format!("{token}x")[1..].to_owned()),
        ),
    ];
    for (n, (expect, right, wrong)) in cases.into_iter().enumerate() {
        let server = Pynetdicom::start(&fixture::standard(), expect, None).await;
        let r = studies(config(&server, Some(right))).await;
        assert_eq!(r.expect("studies"), standard_studies(), "case {n}");
        let r = studies(config(&server, Some(wrong))).await;
        assert!(rejected(&r), "case {n}: {r:?}");
    }
}

#[tokio::test]
async fn it_pynetdicom_stores_only_with_the_identity() {
    let server = Pynetdicom::start(&[], Expect::Password("alice", "s3cret"), None).await;
    let file = fixture::standard().remove(0);
    let item = validate(std::io::Cursor::new(&file), u64::MAX).expect("a valid file");

    let anonymous = Dimse::new(config(&server, None)).expect("valid configuration");
    let r = anonymous.store(&mut &file[..], &item).await;
    assert!(
        matches!(r, Err(UploadError::Refused(_) | UploadError::Unauthorized)),
        "{r:?}"
    );
    let r = Dimse::new(config(&server, Some(password("alice", "wrong"))))
        .expect("valid configuration")
        .store(&mut &file[..], &item)
        .await;
    assert!(matches!(r, Err(UploadError::Unavailable(_))), "{r:?}");

    let b = Dimse::new(config(&server, Some(password("alice", "s3cret"))))
        .expect("valid configuration");
    b.store(&mut &file[..], &item).await.expect("stored");
    let mut back = Vec::new();
    b.fetch(&item.key, &mut back).await.expect("fetch");
    assert!(contract::same_data_set(&back, &file));
}

#[tokio::test]
async fn it_pynetdicom_over_tls_needs_the_certificate_and_the_identity() {
    let pki = Pki::generate();
    let server = Pynetdicom::start(
        &fixture::standard(),
        Expect::Password("alice", "s3cret"),
        Some(&pki),
    )
    .await;
    let tls = |cert: bool| Tls {
        ca: Some(pki.ca.clone().into_bytes()),
        client_cert: cert.then(|| {
            ClientCert::new(
                pki.client_cert.clone().into(),
                pki.client_key.clone().into(),
            )
        }),
    };
    let c = Config {
        tls: Some(tls(true)),
        ..config(&server, Some(password("alice", "s3cret")))
    };
    let r = studies(c).await;
    assert_eq!(
        r.as_deref().ok(),
        Some(&standard_studies()[..]),
        "{r:?}: {}",
        server.log()
    );

    let cases = [
        Config {
            tls: Some(tls(false)),
            ..config(&server, Some(password("alice", "s3cret")))
        },
        Config {
            tls: None,
            ..config(&server, Some(password("alice", "s3cret")))
        },
        Config {
            tls: Some(tls(true)),
            ..config(&server, Some(password("alice", "wrong")))
        },
    ];
    for (n, c) in cases.into_iter().enumerate() {
        let r = studies(c).await;
        assert!(
            matches!(r, Err(BackendError::Unavailable(_))),
            "case {n}: {r:?}"
        );
    }
    let r = studies(Config {
        tls: Some(tls(true)),
        ..config(&server, Some(password("alice", "wrong")))
    })
    .await;
    assert!(rejected(&r), "{r:?}");
}
