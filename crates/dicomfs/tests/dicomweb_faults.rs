//! Behavior of the DICOMweb backend against a scripted HTTP server: paging, client-side
//! matching, retrieve framing and failure mapping.

use std::{fs, path::Path, time::Duration};

use dicomfs::dicomweb::{Auth, Config, DicomWeb};
use dicomfs::domain::{
    Backend, BackendError, Field, InstanceKey, PatientKey, PatientQuery, StudyQuery, Uid,
};
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{header, method, path, query_param},
};

const MULTIPART: &str = r#"multipart/related; type="application/dicom"; boundary=XyZ"#;

fn config(server: &MockServer) -> Config {
    Config {
        url: format!("{}/dicom-web", server.uri()).parse().expect("URL"),
        auth: Some(Auth::bearer("t0ken").expect("token")),
        timeout: Duration::from_millis(500),
        max_listing_bytes: 64 * 1024,
        allow_insecure_http: false,
        ca: None,
        client_cert: None,
    }
}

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

fn backend(server: &MockServer) -> DicomWeb {
    DicomWeb::new(config(server)).expect("loopback http is allowed")
}

fn uid(s: &str) -> Uid {
    Uid::parse(s).expect("UID")
}

fn key() -> InstanceKey {
    InstanceKey {
        study: uid("1.1"),
        series: uid("1.1.1"),
        instance: uid("1.1.1.1"),
    }
}

fn study(n: u32, patient: &str, date: &str) -> Value {
    json!({
        "0020000D": {"vr": "UI", "Value": [format!("1.{n}")]},
        "00100020": {"vr": "LO", "Value": [patient]},
        "00080020": {"vr": "DA", "Value": [date]},
    })
}

fn search(records: &[Value]) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(
        serde_json::to_vec(records).expect("JSON"),
        "application/dicom+json",
    )
}

fn retrieve(body: &[u8]) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.to_vec(), MULTIPART)
}

fn part(data: &[u8]) -> Vec<u8> {
    [
        b"--XyZ\r\nContent-Type: application/dicom\r\n\r\n".as_slice(),
        data,
        b"\r\n",
    ]
    .concat()
}

fn query(r: &Request, name: &str) -> Option<String> {
    r.url
        .query_pairs()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

async fn requests(server: &MockServer) -> Vec<Request> {
    server.received_requests().await.expect("recording is on")
}

async fn fetch(b: &DicomWeb) -> Result<Vec<u8>, BackendError> {
    let mut out = Vec::new();
    let n = b.fetch(&key(), &mut out).await?;
    assert_eq!(n, out.len() as u64);
    Ok(out)
}

#[tokio::test]
async fn retrieve_returns_the_part_body_and_sends_the_token() {
    let server = MockServer::start().await;
    let data: Vec<u8> = (0..=255u8).cycle().take(100_000).collect();
    let body = [part(&data), b"--XyZ--\r\n".to_vec()].concat();
    Mock::given(method("GET"))
        .and(path(
            "/dicom-web/studies/1.1/series/1.1.1/instances/1.1.1.1",
        ))
        .and(header("authorization", "Bearer t0ken"))
        .respond_with(retrieve(&body))
        .mount(&server)
        .await;
    assert_eq!(fetch(&backend(&server)).await.expect("fetched"), data);
    let r = &requests(&server).await[0];
    let accept = r
        .headers
        .get("accept")
        .expect("accept")
        .to_str()
        .expect("text");
    assert!(accept.contains("transfer-syntax=*"), "{accept}");
}

#[tokio::test]
async fn searches_send_basic_credentials() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/dicom-web/studies"))
        .and(header("authorization", "Basic dTpwIHc="))
        .respond_with(search(&[study(1, "P1", "20240101")]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let b = DicomWeb::new(Config {
        auth: Some(Auth::basic("u", "p w").expect("valid")),
        ..config(&server)
    })
    .expect("valid");
    let found = b.studies(&StudyQuery::all(10)).await.expect("authorized");
    assert_eq!(found.items.len(), 1);
    let wrong = DicomWeb::new(Config {
        auth: Some(Auth::basic("u", "x").expect("valid")),
        ..config(&server)
    })
    .expect("valid");
    let e = wrong
        .studies(&StudyQuery::all(10))
        .await
        .expect_err("refused");
    assert!(matches!(e, BackendError::Unauthorized), "{e:?}");
}

#[tokio::test]
async fn a_refused_request_gets_a_new_token_and_is_sent_once_more() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("dir");
    let b = DicomWeb::new(Config {
        auth: Some(counting(dir.path())),
        ..config(&server)
    })
    .expect("valid");
    b.prepare().await.expect("first token");
    assert_eq!(runs(dir.path()), 1);
    Mock::given(method("GET"))
        .and(header("authorization", "Bearer t2"))
        .respond_with(retrieve(&[part(b"DICM"), b"--XyZ--\r\n".to_vec()].concat()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    assert_eq!(fetch(&b).await.expect("renewed"), b"DICM");
    assert_eq!((requests(&server).await.len(), runs(dir.path())), (2, 2));

    server.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let e = b.studies(&StudyQuery::all(10)).await.expect_err("refused");
    assert!(matches!(e, BackendError::Unauthorized), "{e:?}");
    assert_eq!((requests(&server).await.len(), runs(dir.path())), (2, 3));
}

#[tokio::test]
async fn malformed_retrieve_responses_are_protocol_errors() {
    let complete = [part(b"data"), b"--XyZ--".to_vec()].concat();
    let cases: Vec<(&str, ResponseTemplate)> = vec![
        ("truncated", retrieve(&part(b"data"))),
        (
            "two parts",
            retrieve(&[part(b"a"), part(b"b"), b"--XyZ--".to_vec()].concat()),
        ),
        ("no parts", retrieve(b"--XyZ--")),
        (
            "wrong boundary",
            retrieve(&[b"--Other\r\n\r\nx\r\n--Other--".as_slice()].concat()),
        ),
        (
            "not multipart",
            ResponseTemplate::new(200).set_body_raw(complete.clone(), "application/dicom"),
        ),
        (
            "wrong part type",
            retrieve(b"--XyZ\r\nContent-Type: text/html\r\n\r\n<html>\r\n--XyZ--"),
        ),
    ];
    for (name, response) in cases {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(response)
            .mount(&server)
            .await;
        let e = fetch(&backend(&server)).await.expect_err(name);
        assert!(matches!(e, BackendError::Protocol(_)), "{name}: {e:?}");
    }
}

type Expect = fn(&BackendError) -> bool;

#[tokio::test]
async fn http_failures_map_to_backend_errors() {
    let cases: [(u16, Expect); 5] = [
        (401, |e| matches!(e, BackendError::Unauthorized)),
        (404, |e| matches!(e, BackendError::NotFound)),
        (500, |e| matches!(e, BackendError::Unavailable(_))),
        (504, |e| matches!(e, BackendError::Timeout)),
        (302, |e| matches!(e, BackendError::Protocol(_))),
    ];
    for (code, expected) in cases {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(code))
            .mount(&server)
            .await;
        let e = fetch(&backend(&server)).await.expect_err("failure");
        assert!(expected(&e), "{code}: {e:?}");
    }
}

#[tokio::test]
async fn redirects_are_not_followed() {
    let other = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(search(&[]))
        .mount(&other)
        .await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(307).insert_header("location", other.uri() + "/studies"),
        )
        .mount(&server)
        .await;
    let e = backend(&server)
        .studies(&StudyQuery::all(10))
        .await
        .expect_err("redirect");
    assert!(matches!(e, BackendError::Protocol(_)), "{e:?}");
    assert!(
        requests(&other).await.is_empty(),
        "the token stays at the service"
    );
}

#[tokio::test]
async fn a_slow_server_times_out() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(search(&[]).set_delay(Duration::from_secs(3)))
        .mount(&server)
        .await;
    let b = backend(&server);
    let e = b.studies(&StudyQuery::all(10)).await.expect_err("slow");
    assert!(matches!(e, BackendError::Timeout), "{e:?}");
    let e = fetch(&b).await.expect_err("slow");
    assert!(matches!(e, BackendError::Timeout), "{e:?}");
}

#[tokio::test]
async fn a_limited_search_asks_for_one_more_record_to_detect_truncation() {
    let server = MockServer::start().await;
    let all: Vec<Value> = (1..=3).map(|n| study(n, "P", "20240101")).collect();
    Mock::given(method("GET"))
        .and(path("/dicom-web/studies"))
        .respond_with(search(&all))
        .mount(&server)
        .await;
    let b = backend(&server);
    let cut = b.studies(&StudyQuery::all(2)).await.expect("studies");
    assert!(cut.truncated);
    assert_eq!(cut.items.len(), 2);
    let p = b
        .patients(&PatientQuery { limit: 2 })
        .await
        .expect("patients");
    assert!(p.truncated);
    let r = &requests(&server).await[0];
    assert_eq!(query(r, "limit").as_deref(), Some("3"));
    assert_eq!(query(r, "offset").as_deref(), Some("0"));
    assert!(query(r, "includefield").is_some());
}

#[tokio::test]
async fn a_short_page_with_a_warning_continues_at_the_next_offset() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(query_param("offset", "0"))
        .respond_with(
            search(&[study(1, "P", "20240101"), study(2, "P", "20240101")])
                .insert_header("warning", "299 server: results limited"),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(query_param("offset", "2"))
        .respond_with(search(&[study(3, "P", "20240101")]))
        .mount(&server)
        .await;
    let listing = backend(&server)
        .studies(&StudyQuery::all(100))
        .await
        .expect("studies");
    assert!(!listing.truncated);
    assert_eq!(listing.items.len(), 3);
    assert_eq!(requests(&server).await.len(), 2);
}

#[tokio::test]
async fn a_server_that_ignores_the_offset_is_detected() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(search(&[study(1, "P", "20240101")]).insert_header("warning", "299 x: more"))
        .mount(&server)
        .await;
    let e = backend(&server)
        .studies(&StudyQuery::all(100))
        .await
        .expect_err("endless paging");
    assert!(matches!(e, BackendError::Protocol(_)), "{e:?}");
}

#[tokio::test]
async fn server_matches_are_checked_again_on_the_client() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/dicom-web/studies"))
        .respond_with(search(&[
            study(1, "P1", "20240301"),
            study(2, "P10", "20240301"),
            study(3, "P1", "2024"),
            study(4, "P1", "20240401"),
        ]))
        .mount(&server)
        .await;
    let q = StudyQuery {
        patient: Some(PatientKey {
            id: "P1".into(),
            issuer: None,
        }),
        dates: Some(dicomfs::domain::DateRange {
            first: jiff::civil::date(2024, 3, 1),
            last: jiff::civil::date(2024, 3, 31),
        }),
        ..StudyQuery::all(100)
    };
    let found = backend(&server).studies(&q).await.expect("studies");
    let uids: Vec<&str> = found.items.iter().map(|s| s.uid.as_str()).collect();
    assert_eq!(uids, ["1.1"]);
    let r = &requests(&server).await[0];
    assert_eq!(query(r, "PatientID").as_deref(), Some("P1"));
    assert_eq!(query(r, "StudyDate").as_deref(), Some("20240301-20240331"));
}

#[tokio::test]
async fn an_oversized_listing_is_refused() {
    let server = MockServer::start().await;
    let big: Vec<Value> = (1..=2000).map(|n| study(n, "P", "20240101")).collect();
    Mock::given(method("GET"))
        .respond_with(search(&big))
        .mount(&server)
        .await;
    let e = backend(&server)
        .studies(&StudyQuery::all(100_000))
        .await
        .expect_err("too large");
    assert!(matches!(e, BackendError::TooLarge), "{e:?}");
}

#[tokio::test]
async fn scoped_listings_fill_parent_uids_and_treat_unknown_parents_as_empty() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/dicom-web/studies/1.1/series"))
        .respond_with(search(&[json!({
            "0020000E": {"vr": "UI", "Value": ["1.1.1"]},
            "00080060": {"vr": "CS", "Value": ["CT"]},
        })]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/dicom-web/studies/9.9/series"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/dicom-web/studies/1.1/series/1.1.1/instances"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    let b = backend(&server);
    let series = b.series(&uid("1.1")).await.expect("series");
    assert_eq!(series.len(), 1);
    assert_eq!(series[0].study, uid("1.1"));
    assert_eq!(series[0].modality.as_deref(), Some("CT"));
    assert_eq!(b.series(&uid("9.9")).await.expect("empty"), []);
    assert_eq!(
        b.instances(&uid("1.1"), &uid("1.1.1"))
            .await
            .expect("empty"),
        []
    );
}

#[tokio::test]
async fn patterns_reach_the_server_encoded_and_its_matches_stand() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/dicom-web/studies"))
        .respond_with(search(&[study(1, "P1", "20240301")]))
        .mount(&server)
        .await;
    let hostile = "A&B=C#D E?*+%20";
    let mut q = StudyQuery::all(100);
    q.patterns.insert(Field::StudyDescription, hostile.into());
    q.patterns.insert(Field::Modality, "CT".into());
    let found = backend(&server).studies(&q).await.expect("studies");
    assert_eq!(found.items.len(), 1, "the server decides patterns");
    let r = &requests(&server).await[0];
    assert_eq!(query(r, "StudyDescription").as_deref(), Some(hostile));
    assert_eq!(query(r, "ModalitiesInStudy").as_deref(), Some("CT"));
    assert_eq!(query(r, "B"), None, "no parameter is injected");
    let raw = r.url.query().expect("a query");
    assert!(
        raw.contains("StudyDescription=A%26B%3DC%23D+E%3F*%2B%2520"),
        "{raw}"
    );
}

#[tokio::test]
async fn transport_errors_leave_out_the_query() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = closed.local_addr().expect("address").port();
    drop(closed);
    let web = DicomWeb::new(Config {
        url: format!("http://127.0.0.1:{port}/dicom-web")
            .parse()
            .expect("URL"),
        auth: None,
        timeout: Duration::from_millis(500),
        max_listing_bytes: 1024,
        allow_insecure_http: false,
        ca: None,
        client_cert: None,
    })
    .expect("loopback http is allowed");
    let mut q = StudyQuery::all(10);
    q.patterns.insert(Field::PatientName, "PHIMARKER".into());
    let err = web.studies(&q).await.expect_err("nothing listens");
    assert!(matches!(err, BackendError::Unavailable(_)), "{err:?}");
    let shown = format!("{err} {err:?}");
    assert!(!shown.contains("PHIMARKER"), "{shown}");
    assert!(!shown.contains("dicom-web"), "{shown}");
}
