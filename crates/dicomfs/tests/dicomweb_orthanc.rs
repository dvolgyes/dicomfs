//! The backend contract against a real Orthanc server, directly and through an nginx proxy
//! that checks a bearer token and a client certificate. Needs Docker; runs in the `it`
//! profile.

use std::{fs, io::Cursor, time::Duration};

use dicomfs::dicomweb::{Auth, Config, DicomWeb};
use dicomfs::domain::{
    Backend, BackendError, ClientCert, InstanceKey, StudyQuery, Upload, UploadError, validate,
};
use dicomfs::testkit::{Archive, contract, fixture};
use dicomfs_harness::{
    orthanc::{Options, Orthanc, Pki},
    proxy::Proxy,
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

/// A client of `proxy` that trusts the CA of `pki`, if given, and shows the client
/// certificate of `client`, if given.
fn through(proxy: &Proxy, pki: Option<&Pki>, client: Option<&Pki>, auth: Option<Auth>) -> DicomWeb {
    DicomWeb::new(Config {
        url: proxy.dicomweb().parse().expect("URL"),
        auth,
        timeout: Duration::from_secs(30),
        max_listing_bytes: 64 << 20,
        allow_insecure_http: false,
        ca: pki.map(|p| p.ca.clone().into_bytes()),
        client_cert: client
            .map(|p| ClientCert::new(p.client_cert.clone().into(), p.client_key.clone().into())),
    })
    .expect("valid configuration")
}

fn bearer(token: &str) -> Auth {
    Auth::bearer(token).expect("valid")
}

/// Stores a new instance through `b`; returns its key and content.
async fn store(b: &DicomWeb, n: u32) -> (Result<(), UploadError>, InstanceKey, Vec<u8>) {
    let f = fixture::noise("1.2.826.0.1.3680043.10.1499.9", n, 64 << 10);
    let item = validate(Cursor::new(&f), u64::MAX).expect("a valid fixture");
    let r = b.store(&mut &f[..], &item).await.map(drop);
    (r, item.key, f)
}

async fn listed(b: &DicomWeb) -> Result<usize, BackendError> {
    let l = b.studies(&StudyQuery::all(1000)).await?;
    Ok(l.items.len())
}

async fn fetched(b: &DicomWeb, key: &InstanceKey) -> Vec<u8> {
    let mut out = Vec::new();
    b.fetch(key, &mut out).await.expect("fetch");
    out
}

/// nginx with OpenSSL checks the bearer token and the client certificate in front of Orthanc.
#[tokio::test]
async fn it_a_proxy_needs_the_token_and_the_client_certificate() {
    let server = Orthanc::start(&fixture::standard()).await;
    let pki = Pki::generate();
    let proxy = Proxy::start(&server, &pki, &["t0ken"], true);
    let b = through(&proxy, Some(&pki), Some(&pki), Some(bearer("t0ken")));
    contract::run(&b, &Archive::standard(), contract::Fidelity::Bytes).await;
    let (r, key, f) = store(&b, 1).await;
    r.expect("stored");
    assert_eq!(fetched(&b, &key).await, f);

    let stranger = Pki::generate();
    let cases = [
        through(&proxy, Some(&pki), Some(&pki), Some(bearer("t0kem"))),
        through(&proxy, Some(&pki), Some(&pki), None),
        through(&proxy, Some(&pki), None, Some(bearer("t0ken"))),
        through(&proxy, Some(&pki), Some(&stranger), Some(bearer("t0ken"))),
        through(&proxy, None, Some(&pki), Some(bearer("t0ken"))),
        through(&proxy, Some(&stranger), Some(&pki), Some(bearer("t0ken"))),
    ];
    for (n, b) in cases.iter().enumerate() {
        let (listing, (stored, _, _)) = (b.studies(&StudyQuery::all(10)).await, store(b, 2).await);
        let refused = match n {
            0 | 1 => {
                matches!(listing, Err(BackendError::Unauthorized))
                    && matches!(stored, Err(UploadError::Unauthorized))
            }
            2 | 3 => {
                matches!(&listing, Err(BackendError::Protocol(m)) if m.contains("400"))
                    && matches!(&stored, Err(UploadError::Refused(m)) if m.contains("400"))
            }
            _ => {
                matches!(listing, Err(BackendError::Unavailable(_)))
                    && matches!(stored, Err(UploadError::Unavailable(_)))
            }
        };
        assert!(refused, "case {n}: {listing:?} {stored:?}");
    }
    let (r, _, _) = store(&b, 2).await;
    r.expect("no refused store reached Orthanc");
}

/// The token command runs again when the proxy refuses its token. A listing is then sent
/// once more; a store is not, because its body is gone, but the next store has the new token.
/// The command counts its runs in a file. The runtime has several threads, as in the
/// binary, so that the HTTP client notices at once the connections that the old nginx
/// worker closes.
#[tokio::test(flavor = "multi_thread")]
async fn it_the_token_command_follows_the_tokens_of_a_proxy() {
    let server = Orthanc::start(&fixture::standard()).await;
    let pki = Pki::generate();
    let proxy = Proxy::start(&server, &pki, &["first"], false);
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("directory");
    let token = dir.path().join("token");
    fs::write(&token, "first\n").expect("token");
    let counter = dir.path().join("runs");
    let script = dir.path().join("token.sh");
    let line = format!(
        "echo run >> '{}'; cat '{}'",
        counter.display(),
        token.display()
    );
    fs::write(&script, line).expect("script");
    let runs = || fs::read_to_string(&counter).expect("runs").lines().count();
    let auth = Auth::command(&format!("sh {}", script.display())).expect("valid");
    let b = through(&proxy, Some(&pki), None, Some(auth));
    b.prepare().await.expect("the token command runs");
    let count = Archive::standard().studies().len();
    assert_eq!(listed(&b).await.expect("studies"), count);
    assert_eq!(runs(), 1);

    fs::write(&token, "second\n").expect("token");
    proxy.allow(&["second"]);
    assert_eq!(listed(&b).await.expect("studies"), count);
    assert_eq!(runs(), 2);

    fs::write(&token, "third\n").expect("token");
    proxy.allow(&["third"]);
    let (r, _, _) = store(&b, 3).await;
    assert!(matches!(r, Err(UploadError::Unauthorized)), "{r:?}");
    assert_eq!(runs(), 3);
    let (r, key, f) = store(&b, 3).await;
    r.expect("stored with the new token");
    assert_eq!(fetched(&b, &key).await, f);
    assert_eq!(runs(), 3);
}
