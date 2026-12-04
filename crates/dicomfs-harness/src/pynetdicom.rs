//! A disposable DICOM server of pynetdicom in Docker that checks the user identity, for
//! integration tests (`it_` tests). The server is `pynetdicom/scp.py` of this crate.
//!
//! The container publishes its DIMSE port on a free loopback port only, and is removed
//! when the [`Pynetdicom`] value is dropped.

use std::{fs, process::Command, time::Duration};

use crate::orthanc::{Pki, docker};

/// AE title of the server.
pub const AE_TITLE: &str = "PYNETDICOM";

const SOURCES: [(&str, &str); 3] = [
    ("Dockerfile", include_str!("../pynetdicom/Dockerfile")),
    (
        "requirements.txt",
        include_str!("../pynetdicom/requirements.txt"),
    ),
    ("scp.py", include_str!("../pynetdicom/scp.py")),
];

/// The identity that the server accepts; any other identity rejects the association.
#[derive(Debug, Clone, Copy)]
pub enum Expect<'a> {
    User(&'a str),
    Password(&'a str, &'a str),
    Jwt(&'a str),
}

impl Expect<'_> {
    fn env(self) -> [String; 3] {
        let (kind, primary, secondary) = match self {
            Self::User(u) => (1, u, ""),
            Self::Password(u, p) => (2, u, p),
            Self::Jwt(t) => (5, t, ""),
        };
        [
            format!("SCP_ID_TYPE={kind}"),
            format!("SCP_ID_PRIMARY={primary}"),
            format!("SCP_ID_SECONDARY={secondary}"),
        ]
    }
}

#[derive(Debug)]
pub struct Pynetdicom {
    container: String,
    dimse: String,
}

impl Pynetdicom {
    /// Builds the image when needed, starts a server that holds `files` (Part 10) and
    /// accepts `identity`, and waits until it answers. With `tls`, the server uses the
    /// certificate of the [`Pki`] and accepts only clients with a certificate from its CA.
    pub async fn start(files: &[Vec<u8>], identity: Expect<'_>, tls: Option<&Pki>) -> Self {
        let context = tempfile::tempdir().expect("build directory");
        for (name, text) in SOURCES {
            fs::write(context.path().join(name), text).expect("build file");
        }
        let context = context.path().to_str().expect("UTF-8 path").to_owned();
        let image = docker(&["build", "-q", "-t", "dicomfs-test-pynetdicom", &context]);
        let env = identity.env();
        let mut args = vec!["create", "--rm", "-p", "127.0.0.1::11112"];
        for e in &env {
            args.extend(["-e", e]);
        }
        args.push(&image);
        let mut server = Self {
            container: docker(&args),
            dimse: String::new(),
        };
        let data = tempfile::tempdir().expect("directory of the files");
        for (n, f) in files.iter().enumerate() {
            fs::write(data.path().join(format!("{n}.dcm")), f).expect("file");
        }
        server.copy(data.path(), "/data");
        if let Some(pki) = tls {
            let dir = tempfile::tempdir().expect("directory of the TLS files");
            for (name, pem) in [
                ("server.pem", &pki.server_cert),
                ("server.key", &pki.server_key),
                ("ca.pem", &pki.ca),
            ] {
                fs::write(dir.path().join(name), pem).expect("TLS file");
            }
            server.copy(dir.path(), "/tls");
        }
        docker(&["start", &server.container]);
        server.dimse = docker(&["port", &server.container, "11112/tcp"]);
        for _ in 0..120 {
            if server.log().contains("scp ready") {
                return server;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        panic!("pynetdicom did not start within 60 s: {}", server.log());
    }

    fn copy(&self, from: &std::path::Path, to: &str) {
        let from = format!("{}/.", from.display());
        docker(&["cp", &from, &format!("{}:{to}", self.container)]);
    }

    /// Host and port of the DIMSE service, whose AE title is [`AE_TITLE`].
    pub fn dimse(&self) -> (String, u16) {
        let (host, port) = self
            .dimse
            .rsplit_once(':')
            .expect("docker port gives host:port");
        (host.to_owned(), port.parse().expect("port number"))
    }

    /// What the server logged: one line for each identity it checked and each request.
    pub fn log(&self) -> String {
        let out = Command::new("docker")
            .args(["logs", &self.container])
            .output()
            .expect("the docker command runs");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }
}

impl Drop for Pynetdicom {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.container])
            .output();
    }
}
