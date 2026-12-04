//! DICOMweb (QIDO-RS, WADO-RS, STOW-RS) backend for dicomfs.
//!
//! Searches send an explicit `includefield` list, because servers leave out some attributes
//! of `includefield=all`. They page with `limit` and `offset`. The client follows no
//! redirect and no URL that the server supplies, so the credentials reach only the configured
//! service. Errors and logs carry no URL, because query parameters can hold patient data.

mod auth;
mod multipart;
mod qido;
mod stow;

use std::{net::IpAddr, time::Duration};

use crate::domain::{
    Backend, BackendError, BackendId, ClientCert, Instance, InstanceKey, Listing, Patient,
    PatientQuery, Series, Sink, Study, StudyQuery, Uid, attributes,
};
use async_trait::async_trait;
use dicom_dictionary_std::tags;
use dicom_object::InMemDicomObject;
use futures_util::StreamExt;
use reqwest::{
    Certificate, Client, Identity, RequestBuilder, Response, StatusCode, Url, header, redirect,
};
use tokio::io::AsyncWriteExt;

pub use crate::dicomweb::auth::Auth;
use crate::dicomweb::auth::Credential;
use crate::dicomweb::multipart::{Event, MultipartError, Parser};

/// Records requested per search request.
const PAGE: usize = 1000;
/// Most records of one unlimited listing (series of a study, instances of a series).
const MAX_RECORDS: usize = 1_000_000;
const SEARCH: &str = "application/dicom+json";
const RETRIEVE: &str = r#"multipart/related; type="application/dicom"; transfer-syntax=*"#;

/// Settings of a DICOMweb service.
#[derive(Debug, Clone)]
pub struct Config {
    /// Service root, such as `https://pacs.example/dicom-web`.
    pub url: Url,
    pub auth: Option<Auth>,
    /// Limit of one search request, and of each wait for data during a retrieve.
    pub timeout: Duration,
    /// Most bytes of one search response.
    pub max_listing_bytes: u64,
    /// PEM certificates of authorities trusted in addition to the system roots.
    pub ca: Option<Vec<u8>>,
    /// Certificate that the client shows when the server asks for one.
    pub client_cert: Option<ClientCert>,
    /// Allows plain `http` to hosts other than the loopback interface.
    pub allow_insecure_http: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("the DICOMweb URL must use http or https")]
    Scheme,
    #[error("the DICOMweb URL must not contain credentials; give them separately")]
    Credentials,
    #[error(
        "plain http to a host other than loopback exposes patient data and credentials; \
         use https, or allow insecure http explicitly"
    )]
    InsecureHttp,
    #[error("the token is not a valid HTTP header value")]
    Token,
    #[error("the user name must not be empty, and must not contain a colon or control characters")]
    User,
    #[error("the password must not contain control characters")]
    Password,
    #[error("the token command {0}")]
    TokenCommand(String),
    #[error("the CA file holds no valid PEM certificate")]
    Ca,
    #[error(
        "the client certificate and key must be PEM files that hold certificates and one \
         private key, of a type that TLS supports, and the key must match the certificate"
    )]
    ClientCert,
    #[error("cannot set up the HTTP client: {0}")]
    Client(#[source] reqwest::Error),
}

/// A DICOMweb service.
#[derive(Debug)]
pub struct DicomWeb {
    id: BackendId,
    base: Url,
    auth: Option<Auth>,
    timeout: Duration,
    max_listing_bytes: u64,
    client: Client,
    /// Client of stores: a read timeout would end an upload that takes longer than one.
    stores: Client,
}

impl DicomWeb {
    pub fn new(config: Config) -> Result<Self, ConfigError> {
        let mut base = config.url;
        match base.scheme() {
            "https" => {}
            "http" if config.allow_insecure_http || loopback(&base) => {}
            "http" => return Err(ConfigError::InsecureHttp),
            _ => return Err(ConfigError::Scheme),
        }
        if !base.username().is_empty() || base.password().is_some() {
            return Err(ConfigError::Credentials);
        }
        base.set_query(None);
        base.set_fragment(None);
        let certs = match &config.ca {
            Some(pem) => {
                let certs = Certificate::from_pem_bundle(pem).map_err(|_| ConfigError::Ca)?;
                if certs.is_empty() {
                    return Err(ConfigError::Ca);
                }
                certs
            }
            None => Vec::new(),
        };
        let identity = config.client_cert.as_ref().map(identity).transpose()?;
        let builder = || {
            let b = Client::builder()
                .redirect(redirect::Policy::none())
                .connect_timeout(config.timeout)
                .user_agent(concat!("dicomfs/", env!("CARGO_PKG_VERSION")))
                .tls_certs_merge(certs.clone());
            match &identity {
                Some(i) => b.identity(i.clone()),
                None => b,
            }
        };
        let client = builder()
            .read_timeout(config.timeout)
            .build()
            .map_err(ConfigError::Client)?;
        let stores = builder().build().map_err(ConfigError::Client)?;
        Ok(Self {
            id: BackendId::new("dicomweb", base.as_str()),
            base,
            auth: config.auth,
            timeout: config.timeout,
            max_listing_bytes: config.max_listing_bytes,
            client,
            stores,
        })
    }

    fn url(&self, segments: &[&str]) -> Url {
        let mut u = self.base.clone();
        if let Ok(mut path) = u.path_segments_mut() {
            path.pop_if_empty().extend(segments);
        }
        u
    }

    /// Runs the token command for the first time, if there is one.
    pub async fn prepare(&self) -> Result<(), ConfigError> {
        match &self.auth {
            Some(a) => a.prepare().await,
            None => Ok(()),
        }
    }

    fn get(&self, url: Url, accept: &'static str) -> RequestBuilder {
        self.client.get(url).header(header::ACCEPT, accept)
    }

    /// The credential for the next request, if any.
    async fn credential(&self) -> Result<Option<Credential>, BackendError> {
        match &self.auth {
            Some(a) => a.current().await.map(Some),
            None => Ok(None),
        }
    }

    /// Sends a request with the credential. When the server answers 401 and the token
    /// command gives a new token, the request is sent once more.
    async fn send(&self, make: impl Fn() -> RequestBuilder) -> Result<Response, BackendError> {
        let Some(used) = self.credential().await? else {
            return make().send().await.map_err(transport);
        };
        let r = authorized(make(), &used).send().await.map_err(transport)?;
        if r.status() != StatusCode::UNAUTHORIZED {
            return Ok(r);
        }
        match self.renewed(&used).await {
            Some(c) => authorized(make(), &c?).send().await.map_err(transport),
            None => Ok(r),
        }
    }

    /// A new credential after the server refused `used`.
    async fn renewed(&self, used: &Credential) -> Option<Result<Credential, BackendError>> {
        self.auth.as_ref()?.renewed(used).await
    }

    /// Runs a search page by page. Returns the objects and whether more matches exist than
    /// `limit`. Without a limit, more than [`MAX_RECORDS`] matches fail.
    async fn search(
        &self,
        url: &Url,
        limit: Option<usize>,
    ) -> Result<(Vec<InMemDicomObject>, bool), BackendError> {
        let wanted = limit.map_or(MAX_RECORDS, |l| l.saturating_add(1));
        let mut out: Vec<InMemDicomObject> = Vec::new();
        let mut first: Option<InMemDicomObject> = None;
        loop {
            let page = PAGE.min(wanted - out.len());
            let mut u = url.clone();
            u.query_pairs_mut()
                .append_pair("limit", &page.to_string())
                .append_pair("offset", &out.len().to_string());
            let (records, more) = self.page(u).await?;
            let n = records.len();
            if n > 0 && records.first() == first.as_ref() {
                return Err(BackendError::Protocol(
                    "the server repeats search results; it ignores the offset parameter".into(),
                ));
            }
            first = records.first().cloned();
            out.extend(records);
            if out.len() >= wanted {
                return match limit {
                    Some(l) => {
                        out.truncate(l);
                        Ok((out, true))
                    }
                    None => Err(BackendError::TooLarge),
                };
            }
            if n == 0 || (n < page && !more) {
                return Ok((out, false));
            }
        }
    }

    /// One search request. The flag tells whether the server reported a `Warning`, such as
    /// the one for results cut at its own maximum.
    async fn page(&self, url: Url) -> Result<(Vec<InMemDicomObject>, bool), BackendError> {
        let r = self
            .send(|| self.get(url.clone(), SEARCH).timeout(self.timeout))
            .await?;
        let s = r.status();
        tracing::debug!(status = %s, "search");
        if s == StatusCode::NO_CONTENT {
            return Ok((Vec::new(), false));
        }
        if !s.is_success() {
            return Err(status(s));
        }
        let more = r.headers().contains_key(header::WARNING);
        let body = self.body(r).await?;
        Ok((qido::records(&body)?, more))
    }

    async fn body(&self, r: Response) -> Result<Vec<u8>, BackendError> {
        let max = self.max_listing_bytes;
        if r.content_length().is_some_and(|n| n > max) {
            return Err(BackendError::TooLarge);
        }
        let mut out = Vec::new();
        let mut stream = r.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(transport)?;
            if (out.len() + chunk.len()) as u64 > max {
                return Err(BackendError::TooLarge);
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    /// A search below a study or series: an unknown parent gives an empty result.
    async fn scoped(&self, url: &Url) -> Result<Vec<InMemDicomObject>, BackendError> {
        match self.search(url, None).await {
            Ok((objects, _)) => Ok(objects),
            Err(BackendError::NotFound) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }
}

fn authorized(r: RequestBuilder, c: &Credential) -> RequestBuilder {
    r.header(header::AUTHORIZATION, c.value.clone())
}

/// The TLS identity of `c`, after a check that TLS accepts the key with the certificate.
fn identity(c: &ClientCert) -> Result<Identity, ConfigError> {
    let pem = [c.chain(), b"\n", c.key()].concat();
    let i = Identity::from_pem(&pem).map_err(|_| ConfigError::ClientCert)?;
    Client::builder()
        .identity(i.clone())
        .build()
        .map_err(|_| ConfigError::ClientCert)?;
    Ok(i)
}

fn loopback(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let ip = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost") || ip.parse::<IpAddr>().is_ok_and(|a| a.is_loopback())
}

/// Maps a failed transfer. The URL is removed from the message.
fn transport(e: reqwest::Error) -> BackendError {
    let e = e.without_url();
    if e.is_timeout() {
        BackendError::Timeout
    } else {
        BackendError::Unavailable(e.to_string())
    }
}

fn status(s: StatusCode) -> BackendError {
    match s {
        StatusCode::NOT_FOUND | StatusCode::GONE => BackendError::NotFound,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => BackendError::Unauthorized,
        StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT => BackendError::Timeout,
        StatusCode::PAYLOAD_TOO_LARGE => BackendError::TooLarge,
        s if s.is_server_error() || s == StatusCode::TOO_MANY_REQUESTS => {
            BackendError::Unavailable(format!("HTTP status {s}"))
        }
        s => BackendError::Protocol(format!("unexpected HTTP status {s}")),
    }
}

fn malformed(e: &MultipartError) -> BackendError {
    BackendError::Protocol(e.to_string())
}

#[async_trait]
impl Backend for DicomWeb {
    fn id(&self) -> &BackendId {
        &self.id
    }

    /// QIDO-RS has no patient level, so patients are derived from the study listing.
    async fn patients(&self, q: &PatientQuery) -> Result<Listing<Patient>, BackendError> {
        let studies = self.studies(&StudyQuery::all(q.limit)).await?;
        Ok(Listing {
            items: Patient::from_studies(&studies.items),
            truncated: studies.truncated,
        })
    }

    /// The server matches first; the exact conditions are checked again here, because
    /// servers interpret wildcards in values and partial dates in their own ways.
    /// Patterns are not checked again: their matching rules, such as case, are the server's.
    async fn studies(&self, q: &StudyQuery) -> Result<Listing<Study>, BackendError> {
        let mut url = self.url(&["studies"]);
        qido::studies(&mut url, q);
        let (objects, truncated) = self.search(&url, Some(q.limit)).await?;
        let items = qido::convert(&objects, attributes::study)
            .into_iter()
            .filter(|s| q.uid.as_ref().is_none_or(|u| *u == s.uid))
            .filter(|s| q.patient.as_ref().is_none_or(|p| *p == s.patient))
            .filter(|s| q.dates.is_none_or(|r| r.matches(s.at.date.as_deref())))
            .collect();
        Ok(Listing { items, truncated })
    }

    async fn series(&self, study: &Uid) -> Result<Vec<Series>, BackendError> {
        let mut url = self.url(&["studies", study.as_str(), "series"]);
        qido::fields(&mut url, attributes::SERIES);
        let mut objects = self.scoped(&url).await?;
        for o in &mut objects {
            qido::fill(o, tags::STUDY_INSTANCE_UID, study);
        }
        Ok(qido::convert(&objects, attributes::series))
    }

    async fn instances(&self, study: &Uid, series: &Uid) -> Result<Vec<Instance>, BackendError> {
        let mut url = self.url(&[
            "studies",
            study.as_str(),
            "series",
            series.as_str(),
            "instances",
        ]);
        qido::fields(&mut url, attributes::INSTANCE);
        let mut objects = self.scoped(&url).await?;
        for o in &mut objects {
            qido::fill(o, tags::STUDY_INSTANCE_UID, study);
            qido::fill(o, tags::SERIES_INSTANCE_UID, series);
        }
        Ok(qido::convert(&objects, attributes::instance))
    }

    /// WADO-RS retrieve of the original transfer syntax. The response must hold exactly one
    /// `application/dicom` part.
    async fn fetch(&self, key: &InstanceKey, sink: &mut Sink<'_>) -> Result<u64, BackendError> {
        let url = self.url(&[
            "studies",
            key.study.as_str(),
            "series",
            key.series.as_str(),
            "instances",
            key.instance.as_str(),
        ]);
        let r = self.send(|| self.get(url.clone(), RETRIEVE)).await?;
        tracing::debug!(status = %r.status(), "retrieve");
        if !r.status().is_success() {
            return Err(status(r.status()));
        }
        let boundary = r
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(multipart::boundary)
            .ok_or_else(|| {
                BackendError::Protocol("the retrieve response is not multipart/related".into())
            })?;
        let mut parser = Parser::new(&boundary);
        let (mut parts, mut size) = (0, 0u64);
        let mut stream = r.bytes_stream();
        while let Some(chunk) = stream.next().await {
            parser.feed(&chunk.map_err(transport)?);
            while let Some(event) = parser.next().map_err(|e| malformed(&e))? {
                match event {
                    Event::Part(headers) => {
                        parts += 1;
                        if parts > 1 {
                            return Err(BackendError::Protocol(
                                "the retrieve response holds more than one instance".into(),
                            ));
                        }
                        let media = multipart::header(&headers, "content-type")
                            .and_then(|v| v.split(';').next())
                            .map(str::trim);
                        if media.is_some_and(|m| !m.eq_ignore_ascii_case("application/dicom")) {
                            return Err(BackendError::Protocol(
                                "the retrieve response part is not application/dicom".into(),
                            ));
                        }
                    }
                    Event::Body(bytes) => {
                        sink.write_all(&bytes).await?;
                        size += bytes.len() as u64;
                    }
                    Event::End => {}
                }
            }
        }
        parser.finish().map_err(|e| malformed(&e))?;
        if parts == 0 {
            return Err(BackendError::Protocol(
                "the retrieve response holds no instance".into(),
            ));
        }
        sink.flush().await?;
        Ok(size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(url: &str) -> Config {
        Config {
            url: Url::parse(url).expect("URL"),
            auth: None,
            timeout: Duration::from_secs(5),
            max_listing_bytes: 1 << 20,
            allow_insecure_http: false,
            ca: None,
            client_cert: None,
        }
    }

    #[test]
    fn plain_http_is_refused_except_to_loopback_or_when_allowed() {
        for ok in [
            "https://pacs.test/web",
            "http://localhost:8042/dicom-web",
            "http://127.0.0.1/x",
            "http://[::1]/x",
        ] {
            assert!(DicomWeb::new(config(ok)).is_ok(), "{ok}");
        }
        let remote = "http://pacs.test/web";
        assert!(matches!(
            DicomWeb::new(config(remote)),
            Err(ConfigError::InsecureHttp)
        ));
        let allowed = Config {
            allow_insecure_http: true,
            ..config(remote)
        };
        assert!(DicomWeb::new(allowed).is_ok());
        assert!(matches!(
            DicomWeb::new(config("ftp://pacs.test/")),
            Err(ConfigError::Scheme)
        ));
        assert!(matches!(
            DicomWeb::new(config("https://u:p@pacs.test/")),
            Err(ConfigError::Credentials)
        ));
    }

    #[test]
    fn paths_join_the_base_and_drop_its_query() {
        let w = DicomWeb::new(config("https://pacs.test/dicom-web/?x=1#f")).expect("valid");
        assert_eq!(
            w.url(&["studies", "1.2"]).as_str(),
            "https://pacs.test/dicom-web/studies/1.2"
        );
        assert_eq!(w.id().as_str(), "dicomweb:https://pacs.test/dicom-web/");
    }

    #[test]
    fn credentials_are_hidden() {
        let a = Auth::bearer("s3cret").expect("valid");
        let c = Config {
            auth: Some(a),
            ..config("https://pacs.test/")
        };
        let w = DicomWeb::new(c).expect("valid");
        assert!(!format!("{w:?}").contains("s3cret"));
    }

    #[test]
    fn statuses_map_to_backend_errors() {
        assert!(matches!(
            status(StatusCode::NOT_FOUND),
            BackendError::NotFound
        ));
        assert!(matches!(
            status(StatusCode::FORBIDDEN),
            BackendError::Unauthorized
        ));
        assert!(matches!(
            status(StatusCode::GATEWAY_TIMEOUT),
            BackendError::Timeout
        ));
        assert!(matches!(
            status(StatusCode::SERVICE_UNAVAILABLE),
            BackendError::Unavailable(_)
        ));
        assert!(matches!(
            status(StatusCode::IM_A_TEAPOT),
            BackendError::Protocol(_)
        ));
    }
}
