//! A disposable Orthanc server in Docker, for integration tests (`it_` tests).
//!
//! The container publishes its HTTP and DIMSE ports on free loopback ports only, and is
//! removed when the [`Orthanc`] value is dropped.

use std::{fs, process::Command, time::Duration};

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use reqwest::{Client, Method, RequestBuilder};

/// Pinned image: Orthanc with the DICOMweb plugin.
pub const IMAGE: &str =
    "orthancteam/orthanc@sha256:25738bcd515926ac8d33cacf09729a410a32c0a65d6cb8e61bd86fce81a4cd30";

/// AE title of the DIMSE service.
pub const AE_TITLE: &str = "ORTHANC";

/// Directory of the index and the files in the image.
const STORAGE: &str = "/var/lib/orthanc/db";

/// Directory of the DICOM TLS files in the container.
const TLS: &str = "/tls";

/// Settings of a server beyond the defaults.
#[derive(Debug, Default, Clone, Copy)]
pub struct Options<'a> {
    /// User name and password that HTTP requests must give (HTTP Basic). Without it, HTTP
    /// needs no authentication.
    pub user: Option<(&'a str, &'a str)>,
    /// DICOM TLS on the DIMSE port. The server accepts only clients with a certificate from
    /// the CA of the [`Pki`].
    pub tls: Option<&'a Pki>,
}

/// Certificates for DICOM TLS, in PEM: one CA signs the server certificate, for
/// `127.0.0.1`, and a client certificate.
#[derive(Debug, Clone)]
pub struct Pki {
    pub ca: String,
    pub server_cert: String,
    pub server_key: String,
    pub client_cert: String,
    pub client_key: String,
}

impl Pki {
    /// Makes new keys and certificates. Each certificate has its own subject name, because
    /// OpenSSL takes a certificate whose subject is its issuer as self-signed. They have the
    /// extensions that the strict checks of OpenSSL require, which Python 3.13 enables.
    pub fn generate() -> Self {
        let mut params = CertificateParams::new(Vec::new()).expect("CA parameters");
        params
            .distinguished_name
            .push(DnType::CommonName, "dicomfs test CA");
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let key = KeyPair::generate().expect("CA key");
        let ca = params.self_signed(&key).expect("CA certificate");
        let issuer = Issuer::new(params, key);
        let signed = |name: &str, purpose: ExtendedKeyUsagePurpose| {
            let key = KeyPair::generate().expect("key");
            let mut params = CertificateParams::new(vec![name.to_owned()]).expect("parameters");
            params.distinguished_name.push(DnType::CommonName, name);
            params.use_authority_key_identifier_extension = true;
            params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
            params.extended_key_usages = vec![purpose];
            let cert = params.signed_by(&key, &issuer).expect("certificate");
            (cert.pem(), key.serialize_pem())
        };
        let (server_cert, server_key) = signed("127.0.0.1", ExtendedKeyUsagePurpose::ServerAuth);
        let (client_cert, client_key) = signed("dicomfs", ExtendedKeyUsagePurpose::ClientAuth);
        Self {
            ca: ca.pem(),
            server_cert,
            server_key,
            client_cert,
            client_key,
        }
    }
}

#[derive(Debug)]
pub struct Orthanc {
    container: String,
    root: String,
    dimse: String,
    user: Option<(String, String)>,
}

impl Orthanc {
    /// Starts a server, waits until it answers, and stores `files` (Part 10) in it.
    pub async fn start(files: &[Vec<u8>]) -> Self {
        Self::launch(files, &[], Options::default()).await
    }

    /// As [`Self::start`], with `options`.
    pub async fn start_with(files: &[Vec<u8>], options: Options<'_>) -> Self {
        Self::launch(files, &[], options).await
    }

    /// As [`Self::start`], but the server keeps its index and files in RAM, in a tmpfs of
    /// at most `bytes`, so that disk writes do not disturb measurements.
    pub async fn start_in_memory(files: &[Vec<u8>], bytes: u64) -> Self {
        let tmpfs = format!("{STORAGE}:rw,size={bytes}");
        Self::launch(files, &["--tmpfs", &tmpfs], Options::default()).await
    }

    async fn launch(files: &[Vec<u8>], extra: &[&str], options: Options<'_>) -> Self {
        let users = options.user.map(|(user, password)| {
            format!(
                "ORTHANC__REGISTERED_USERS={}",
                serde_json::json!({ user: password })
            )
        });
        let mut args = vec![
            "create",
            "--rm",
            "-p",
            "127.0.0.1::8042",
            "-p",
            "127.0.0.1::4242",
            "-e",
            "DICOM_WEB_PLUGIN_ENABLED=true",
            "-e",
            "ORTHANC__DICOM_ALWAYS_ALLOW_FIND=true",
            "-e",
            "ORTHANC__DICOM_ALWAYS_ALLOW_GET=true",
            "-e",
            "ORTHANC__DEFAULT_ENCODING=Utf8",
        ];
        match &users {
            Some(users) => args.extend(["-e", "ORTHANC__AUTHENTICATION_ENABLED=true", "-e", users]),
            None => args.extend(["-e", "ORTHANC__AUTHENTICATION_ENABLED=false"]),
        }
        if options.tls.is_some() {
            args.extend([
                "-e",
                "ORTHANC__DICOM_TLS_ENABLED=true",
                "-e",
                "ORTHANC__DICOM_TLS_CERTIFICATE=/tls/server.pem",
                "-e",
                "ORTHANC__DICOM_TLS_PRIVATE_KEY=/tls/server.key",
                "-e",
                "ORTHANC__DICOM_TLS_TRUSTED_CERTIFICATES=/tls/clients.pem",
                "-e",
                "ORTHANC__DICOM_TLS_REMOTE_CERTIFICATE_REQUIRED=true",
            ]);
        }
        args.extend_from_slice(extra);
        args.push(IMAGE);
        let mut server = Self {
            container: docker(&args),
            root: String::new(),
            dimse: String::new(),
            user: options.user.map(|(u, p)| (u.to_owned(), p.to_owned())),
        };
        if let Some(pki) = options.tls {
            let dir = tempfile::tempdir().expect("directory of the TLS files");
            for (name, pem) in [
                ("server.pem", &pki.server_cert),
                ("server.key", &pki.server_key),
                ("clients.pem", &pki.ca),
            ] {
                fs::write(dir.path().join(name), pem).expect("TLS file");
            }
            let from = format!("{}/.", dir.path().display());
            docker(&["cp", &from, &format!("{}:{TLS}", server.container)]);
        }
        docker(&["start", &server.container]);
        server.root = format!(
            "http://{}",
            docker(&["port", &server.container, "8042/tcp"])
        );
        server.dimse = docker(&["port", &server.container, "4242/tcp"]);
        let http = Client::new();
        server.ready(&http).await;
        for f in files {
            let r = server
                .request(&http, Method::POST, "/instances")
                .body(f.clone())
                .send()
                .await
                .expect("upload to Orthanc");
            assert!(r.status().is_success(), "Orthanc refused a fixture: {r:?}");
        }
        server
    }

    /// Root of the DICOMweb service.
    pub fn dicomweb(&self) -> String {
        format!("{}/dicom-web", self.root)
    }

    /// Host and port of the DIMSE service, whose AE title is [`AE_TITLE`].
    pub fn dimse(&self) -> (String, u16) {
        let (host, port) = self
            .dimse
            .rsplit_once(':')
            .expect("docker port gives host:port");
        (host.to_owned(), port.parse().expect("port number"))
    }

    /// ID of the Docker container.
    pub(crate) fn container(&self) -> &str {
        &self.container
    }

    fn request(&self, http: &Client, method: Method, path: &str) -> RequestBuilder {
        let r = http.request(method, format!("{}{path}", self.root));
        match &self.user {
            Some((user, password)) => r.basic_auth(user, Some(password)),
            None => r,
        }
    }

    async fn ready(&self, http: &Client) {
        for _ in 0..120 {
            let r = self.request(http, Method::GET, "/system").send().await;
            if r.is_ok_and(|r| r.status().is_success()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        panic!("Orthanc did not answer within 60 s");
    }
}

impl Drop for Orthanc {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.container])
            .output();
    }
}

/// Runs docker with `args`, and returns the first line of its output.
pub(crate) fn docker(args: &[&str]) -> String {
    let out = Command::new("docker")
        .args(args)
        .output()
        .expect("the docker command runs");
    assert!(
        out.status.success(),
        "docker {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("docker output is text")
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned()
}
