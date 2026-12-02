//! A disposable Orthanc server in Docker, for integration tests (`it_` tests).
//!
//! The container publishes its HTTP and DIMSE ports on free loopback ports only, and is
//! removed when the [`Orthanc`] value is dropped.

use std::{process::Command, time::Duration};

/// Pinned image: Orthanc with the DICOMweb plugin.
pub const IMAGE: &str =
    "orthancteam/orthanc@sha256:25738bcd515926ac8d33cacf09729a410a32c0a65d6cb8e61bd86fce81a4cd30";

/// AE title of the DIMSE service.
pub const AE_TITLE: &str = "ORTHANC";

/// Directory of the index and the files in the image.
const STORAGE: &str = "/var/lib/orthanc/db";

#[derive(Debug)]
pub struct Orthanc {
    container: String,
    root: String,
    dimse: String,
}

impl Orthanc {
    /// Starts a server, waits until it answers, and stores `files` (Part 10) in it.
    pub async fn start(files: &[Vec<u8>]) -> Self {
        Self::launch(files, &[]).await
    }

    /// As [`Self::start`], but the server keeps its index and files in RAM, in a tmpfs of
    /// at most `bytes`, so that disk writes do not disturb measurements.
    pub async fn start_in_memory(files: &[Vec<u8>], bytes: u64) -> Self {
        let tmpfs = format!("{STORAGE}:rw,size={bytes}");
        Self::launch(files, &["--tmpfs", &tmpfs]).await
    }

    async fn launch(files: &[Vec<u8>], extra: &[&str]) -> Self {
        let mut args = vec![
            "run",
            "-d",
            "--rm",
            "-p",
            "127.0.0.1::8042",
            "-p",
            "127.0.0.1::4242",
            "-e",
            "DICOM_WEB_PLUGIN_ENABLED=true",
            "-e",
            "ORTHANC__AUTHENTICATION_ENABLED=false",
            "-e",
            "ORTHANC__DICOM_ALWAYS_ALLOW_FIND=true",
            "-e",
            "ORTHANC__DICOM_ALWAYS_ALLOW_GET=true",
            "-e",
            "ORTHANC__DEFAULT_ENCODING=Utf8",
        ];
        args.extend_from_slice(extra);
        args.push(IMAGE);
        let container = docker(&args);
        let server = Self {
            root: format!("http://{}", docker(&["port", &container, "8042/tcp"])),
            dimse: docker(&["port", &container, "4242/tcp"]),
            container,
        };
        let http = reqwest::Client::new();
        server.ready(&http).await;
        for f in files {
            let r = http
                .post(format!("{}/instances", server.root))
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

    async fn ready(&self, http: &reqwest::Client) {
        for _ in 0..120 {
            let r = http.get(format!("{}/system", self.root)).send().await;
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

fn docker(args: &[&str]) -> String {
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
        .expect("docker printed a line")
        .trim()
        .to_owned()
}
