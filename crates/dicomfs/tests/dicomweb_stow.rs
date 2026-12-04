//! STOW-RS against a scripted HTTP server: request framing, response outcomes and failures.

use std::{fs, io::Cursor, path::Path, time::Duration};

use dicomfs::dicomweb::{Auth, Config, DicomWeb};
use dicomfs::domain::{Item, Receipt, Upload, UploadError, validate};
use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, net::TcpListener};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

/// A token command that prints `t1`, `t2`, ... and counts its runs in `dir/runs`.
fn counting(dir: &Path) -> Auth {
    let script = dir.join("token.sh");
    fs::write(&script, r#"echo x >> "$1"; echo "t$(( $(wc -l < "$1") ))""#).expect("script");
    let runs = dir.join("runs");
    Auth::command(&format!("sh {} {}", script.display(), runs.display())).expect("valid")
}

fn runs(dir: &Path) -> usize {
    fs::read_to_string(dir.join("runs")).map_or(0, |s| s.lines().count())
}

fn config(url: &str) -> Config {
    Config {
        url: format!("{url}/dicom-web").parse().expect("URL"),
        auth: Some(Auth::bearer("t0ken").expect("token")),
        timeout: Duration::from_millis(500),
        max_listing_bytes: 64 * 1024,
        allow_insecure_http: false,
        ca: None,
        client_cert: None,
    }
}

fn backend(url: &str) -> DicomWeb {
    DicomWeb::new(config(url)).expect("loopback http is allowed")
}

fn file() -> (Vec<u8>, Item) {
    let f = dicomfs::testkit::fixture::standard().swap_remove(0);
    let item = validate(Cursor::new(&f), u64::MAX).expect("a valid fixture");
    (f, item)
}

fn sop(uid: &str) -> Value {
    json!({"00081155": {"vr": "UI", "Value": [uid]}})
}

fn with(mut v: Value, tag: &str, vr: &str, value: u64) -> Value {
    v[tag] = json!({"vr": vr, "Value": [value]});
    v
}

fn response(referenced: &[&Value], failed: &[&Value]) -> Value {
    let mut r = json!({});
    if !referenced.is_empty() {
        r["00081199"] = json!({"vr": "SQ", "Value": referenced});
    }
    if !failed.is_empty() {
        r["00081198"] = json!({"vr": "SQ", "Value": failed});
    }
    r
}

fn answer(status: u16, body: &Value) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_raw(
        serde_json::to_vec(body).expect("JSON"),
        "application/dicom+json",
    )
}

async fn store(server: &MockServer, reply: ResponseTemplate) -> Result<Receipt, UploadError> {
    server.reset().await;
    Mock::given(method("POST"))
        .and(path("/dicom-web/studies"))
        .respond_with(reply)
        .mount(server)
        .await;
    let (f, item) = file();
    backend(&server.uri()).store(&mut f.as_slice(), &item).await
}

#[tokio::test]
async fn a_refused_store_is_not_sent_again_and_the_next_one_has_a_new_token() {
    let server = MockServer::start().await;
    let (f, item) = file();
    Mock::given(method("POST"))
        .and(header("authorization", "Bearer t2"))
        .respond_with(answer(
            200,
            &response(&[&sop(item.key.instance.as_str())], &[]),
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().expect("dir");
    let b = DicomWeb::new(Config {
        auth: Some(counting(dir.path())),
        ..config(&server.uri())
    })
    .expect("valid");
    b.prepare().await.expect("first token");
    let e = b
        .store(&mut f.as_slice(), &item)
        .await
        .expect_err("refused");
    assert!(matches!(e, UploadError::Unauthorized), "{e:?}");
    let sent = || async { server.received_requests().await.expect("recorded").len() };
    assert_eq!((sent().await, runs(dir.path())), (1, 2));
    b.store(&mut f.as_slice(), &item)
        .await
        .expect("stored with the new token");
    assert_eq!((sent().await, runs(dir.path())), (2, 2));
}

#[tokio::test]
async fn a_store_posts_one_exact_part_and_follows_no_response_url() {
    let server = MockServer::start().await;
    let (f, item) = file();
    let uid = item.key.instance.as_str();
    let mut stored = sop(uid);
    stored["00081190"] = json!({"vr": "UR", "Value": [format!("{}/elsewhere", server.uri())]});
    Mock::given(method("POST"))
        .and(path("/dicom-web/studies"))
        .and(header("authorization", "Bearer t0ken"))
        .and(header("accept", "application/dicom+json"))
        .respond_with(answer(200, &response(&[&stored], &[])))
        .expect(1)
        .mount(&server)
        .await;

    let r = backend(&server.uri())
        .store(&mut f.as_slice(), &item)
        .await
        .expect("stored");
    assert_eq!(r, Receipt::default());

    let requests = server.received_requests().await.expect("recording is on");
    assert_eq!(requests.len(), 1, "no request follows the response");
    let q = &requests[0];
    let kind = q.headers["content-type"].to_str().expect("ASCII");
    let b = kind
        .strip_prefix(r#"multipart/related; type="application/dicom"; boundary="#)
        .expect("one multipart/related part of application/dicom");
    let body = [
        format!("--{b}\r\nContent-Type: application/dicom\r\n\r\n").as_bytes(),
        &f,
        format!("\r\n--{b}--\r\n").as_bytes(),
    ]
    .concat();
    assert!(q.body == body, "the body is the file in one part");
    assert_eq!(
        q.headers["content-length"].to_str().expect("ASCII"),
        body.len().to_string()
    );
    assert!(!q.headers.contains_key("transfer-encoding"));
}

#[tokio::test]
async fn the_response_decides_the_outcome() {
    let server = MockServer::start().await;
    let (_, item) = file();
    let me = sop(item.key.instance.as_str());
    let other = sop("1.2.3.4");

    assert_eq!(
        store(&server, ResponseTemplate::new(200)).await.ok(),
        Some(Receipt::default()),
        "a 200 without a body means stored"
    );
    assert_eq!(
        store(&server, answer(200, &response(&[&other, &me], &[])))
            .await
            .ok(),
        Some(Receipt::default())
    );
    let warned = with(me.clone(), "00081196", "US", 0xB000);
    assert_eq!(
        store(&server, answer(202, &response(&[&warned], &[])))
            .await
            .ok(),
        Some(Receipt {
            warnings: vec!["warning reason B000".into()]
        })
    );
    assert_eq!(
        store(&server, answer(202, &response(&[&me], &[])))
            .await
            .ok(),
        Some(Receipt {
            warnings: vec!["HTTP status 202 Accepted".into()]
        })
    );

    let duplicate = with(me.clone(), "00081197", "US", 0x0111);
    assert!(matches!(
        store(&server, answer(200, &response(&[], &[&duplicate]))).await,
        Err(UploadError::Exists)
    ));
    assert!(matches!(
        store(&server, answer(409, &response(&[], &[&duplicate]))).await,
        Err(UploadError::Exists)
    ));
    let refused = with(me.clone(), "00081197", "US", 0xA700);
    match store(&server, answer(409, &response(&[], &[&refused]))).await {
        Err(UploadError::Refused(m)) => assert_eq!(m, "failure reason A700"),
        r => panic!("unexpected {r:?}"),
    }
    let failed_other = with(other.clone(), "00081197", "US", 0x0111);
    for (status, body) in [
        (200, response(&[&other], &[])),
        (202, response(&[&other], &[&failed_other])),
        (202, json!("not a store response")),
        (409, json!({})),
    ] {
        assert!(
            matches!(
                store(&server, answer(status, &body)).await,
                Err(UploadError::Refused(_))
            ),
            "{status} {body}"
        );
    }
}

#[tokio::test]
async fn http_failures_map_to_upload_errors() {
    let server = MockServer::start().await;
    for (status, want) in [
        (401, "Unauthorized"),
        (403, "Unauthorized"),
        (413, "TooLarge"),
        (408, "Timeout"),
        (504, "Timeout"),
        (429, "Unavailable"),
        (503, "Unavailable"),
        (400, "Refused"),
        (404, "Refused"),
        (405, "Refused"),
        (415, "Refused"),
        (302, "Protocol"),
    ] {
        let reply = ResponseTemplate::new(status).insert_header("location", "/elsewhere");
        let got = format!("{:?}", store(&server, reply).await.expect_err("fails"));
        assert!(got.starts_with(want), "{status}: {got}");
    }
    let requests = server.received_requests().await.expect("recording is on");
    assert_eq!(requests.len(), 1, "the redirect is not followed");
}

#[tokio::test]
async fn an_oversized_response_is_a_protocol_error() {
    let server = MockServer::start().await;
    let huge = ResponseTemplate::new(200).set_body_raw(vec![b' '; 65 * 1024], "application/json");
    assert!(matches!(
        store(&server, huge).await,
        Err(UploadError::Protocol(_))
    ));
}

#[tokio::test]
async fn a_file_shorter_than_validated_fails() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let (f, item) = file();
    let short = &f[..f.len() - 1];
    let r = backend(&server.uri()).store(&mut &short[..], &item).await;
    assert!(matches!(r, Err(UploadError::Io(_))), "{r:?}");
}

#[tokio::test]
async fn a_slow_answer_times_out() {
    let server = MockServer::start().await;
    let slow = ResponseTemplate::new(200).set_delay(Duration::from_secs(3));
    assert!(matches!(
        store(&server, slow).await,
        Err(UploadError::Timeout)
    ));
}

#[tokio::test]
async fn a_server_that_stops_reading_times_out() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    let held = tokio::spawn(async move {
        let (s, _) = listener.accept().await.expect("accept");
        tokio::time::sleep(Duration::from_secs(10)).await;
        drop(s);
    });
    let (_, mut item) = file();
    item.len = 1 << 30;
    let mut zeros = tokio::io::repeat(0).take(item.len);
    let r = tokio::time::timeout(
        Duration::from_secs(5),
        backend(&url).store(&mut zeros, &item),
    )
    .await
    .expect("the store gives up by itself");
    assert!(matches!(r, Err(UploadError::Timeout)), "{r:?}");
    held.abort();
}

#[tokio::test]
async fn an_unreachable_server_is_unavailable() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    drop(listener);
    let (f, item) = file();
    let r = backend(&url).store(&mut f.as_slice(), &item).await;
    match r {
        Err(UploadError::Unavailable(m)) => assert!(!m.contains("127.0.0.1"), "{m}"),
        r => panic!("unexpected {r:?}"),
    }
}

#[tokio::test]
async fn a_slow_reader_that_keeps_reading_gets_the_whole_file() {
    use tokio::io::AsyncWriteExt;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    let (_, mut item) = file();
    item.len = 16 << 20;
    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.expect("accept");
        let (mut buf, mut total) = (vec![0; 64 * 1024], 0u64);
        let started = tokio::time::Instant::now();
        while total < item.len {
            let n = s.read(&mut buf).await.expect("read");
            assert_ne!(n, 0, "the client closed early");
            total += n as u64;
            if started.elapsed() < Duration::from_millis(1200) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
            .await
            .expect("answer");
        started.elapsed()
    });
    let mut zeros = tokio::io::repeat(0).take(item.len);
    let r = backend(&url).store(&mut zeros, &item).await;
    let took = server.await.expect("server");
    assert!(
        took > Duration::from_secs(1),
        "the test is too fast: {took:?}"
    );
    assert!(matches!(r, Ok(ref t) if *t == Receipt::default()), "{r:?}");
}
