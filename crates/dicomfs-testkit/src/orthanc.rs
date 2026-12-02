//! A disposable Orthanc server in Docker, for integration tests (`it_` tests).
//!
//! The container publishes its HTTP port on a free loopback port only, and is removed when
//! the [`Orthanc`] value is dropped.

use std::{process::Command, time::Duration};

/// Pinned image: Orthanc with the DICOMweb plugin.
pub const IMAGE: &str =
    "orthancteam/orthanc@sha256:25738bcd515926ac8d33cacf09729a410a32c0a65d6cb8e61bd86fce81a4cd30";

#[derive(Debug)]
pub struct Orthanc {
    container: String,
    root: String,
}

impl Orthanc {
    /// Starts a server, waits until it answers, and stores `files` (Part 10) in it.
    pub async fn start(files: &[Vec<u8>]) -> Self {
        let container = docker(&[
            "run",
            "-d",
            "--rm",
            "-p",
            "127.0.0.1::8042",
            "-e",
            "DICOM_WEB_PLUGIN_ENABLED=true",
            "-e",
            "ORTHANC__AUTHENTICATION_ENABLED=false",
            IMAGE,
        ]);
        let server = Self {
            root: format!("http://{}", docker(&["port", &container, "8042/tcp"])),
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
