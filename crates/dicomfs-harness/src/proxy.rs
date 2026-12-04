//! An nginx proxy in Docker in front of an [`Orthanc`] server, for integration tests
//! (`it_` tests). It serves HTTPS with OpenSSL, can ask for a client certificate, and
//! accepts only the bearer tokens that it is given.

use std::{fmt::Write, fs, process::Command, time::Duration};

use crate::orthanc::{Orthanc, Pki, docker};

/// Pinned image: nginx 1.29.8 with OpenSSL 3.5, Alpine.
pub const IMAGE: &str =
    "nginx@sha256:5616878291a2eed594aee8db4dade5878cf7edcb475e59193904b198d9b830de";

/// Directory of the configuration in the image.
const ETC: &str = "/etc/nginx";

/// The text that nginx writes when a worker starts.
const STARTED: &str = "start worker process ";

/// The text that nginx writes when a worker has ended.
const ENDED: &str = "exited with code";

#[derive(Debug)]
pub struct Proxy {
    container: String,
    network: String,
    orthanc: String,
    root: String,
    client_cert: bool,
}

impl Proxy {
    /// Starts a proxy to `orthanc` with the server certificate of `pki`. It accepts requests
    /// with one of `tokens` as bearer token, and answers 401 to others. With `client_cert`,
    /// it also needs a client certificate from the CA of `pki`.
    pub fn start(orthanc: &Orthanc, pki: &Pki, tokens: &[&str], client_cert: bool) -> Self {
        let network = format!("dicomfs-test-{}", orthanc.container());
        docker(&["network", "create", &network]);
        docker(&[
            "network",
            "connect",
            "--alias",
            "orthanc",
            &network,
            orthanc.container(),
        ]);
        let mut proxy = Self {
            container: String::new(),
            network,
            orthanc: orthanc.container().to_owned(),
            root: String::new(),
            client_cert,
        };
        proxy.container = docker(&[
            "create",
            "--rm",
            "--network",
            &proxy.network,
            "-p",
            "127.0.0.1::8443",
            "--entrypoint",
            "nginx",
            IMAGE,
            "-g",
            "daemon off;",
        ]);
        let dir = tempfile::tempdir().expect("directory of the proxy files");
        for (name, pem) in [
            ("server.pem", &pki.server_cert),
            ("server.key", &pki.server_key),
            ("ca.pem", &pki.ca),
        ] {
            fs::write(dir.path().join(name), pem).expect("TLS file");
        }
        let from = format!("{}/.", dir.path().display());
        docker(&["cp", &from, &format!("{}:{ETC}/tls", proxy.container)]);
        proxy.configure(tokens);
        docker(&["start", &proxy.container]);
        proxy.wait(STARTED, 1);
        proxy.root = format!(
            "https://{}",
            docker(&["port", &proxy.container, "8443/tcp"])
        );
        proxy
    }

    /// Root of the DICOMweb service through the proxy.
    pub fn dicomweb(&self) -> String {
        format!("{}/dicom-web", self.root)
    }

    /// Replaces the accepted tokens, and waits until the worker with the old list has ended.
    pub fn allow(&self, tokens: &[&str]) {
        let ended = self.count(ENDED);
        self.configure(tokens);
        docker(&["exec", &self.container, "nginx", "-s", "reload"]);
        self.wait(ENDED, ended + 1);
    }

    fn configure(&self, tokens: &[&str]) {
        let dir = tempfile::tempdir().expect("directory of the proxy configuration");
        let path = dir.path().join("nginx.conf");
        fs::write(&path, config(tokens, self.client_cert)).expect("configuration");
        let to = format!("{}:{ETC}/nginx.conf", self.container);
        docker(&["cp", path.to_str().expect("UTF-8 path"), &to]);
    }

    /// The number of times that nginx wrote `text`.
    fn count(&self, text: &str) -> usize {
        logs(&self.container).matches(text).count()
    }

    /// Waits until nginx wrote `text` `n` times.
    fn wait(&self, text: &str, n: usize) {
        for _ in 0..600 {
            if self.count(text) >= n {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!(
            "nginx did not write {text:?} {n} times within 60 s\n{}",
            logs(&self.container)
        );
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        for args in [
            &["rm", "-f", &self.container][..],
            &["network", "disconnect", "-f", &self.network, &self.orthanc],
            &["network", "rm", &self.network],
        ] {
            let _ = Command::new("docker").args(args).output();
        }
    }
}

/// The nginx configuration. A token must be a plain word, so that it needs no quoting.
fn config(tokens: &[&str], client_cert: bool) -> String {
    let mut map = String::new();
    for t in tokens {
        assert!(
            !t.is_empty() && t.chars().all(|c| c.is_ascii_alphanumeric()),
            "token {t:?}"
        );
        writeln!(map, "        \"Bearer {t}\" 1;").expect("a String takes any text");
    }
    let verify = if client_cert {
        format!("ssl_client_certificate {ETC}/tls/ca.pem;\n        ssl_verify_client on;")
    } else {
        "ssl_verify_client off;".to_owned()
    };
    format!(
        "worker_processes 1;
error_log stderr notice;
pid /tmp/nginx.pid;
events {{}}
http {{
    access_log off;
    map $http_authorization $allowed {{
        default 0;
{map}    }}
    server {{
        listen 8443 ssl;
        ssl_certificate {ETC}/tls/server.pem;
        ssl_certificate_key {ETC}/tls/server.key;
        {verify}
        client_max_body_size 0;
        location / {{
            if ($allowed = 0) {{
                return 401;
            }}
            proxy_pass http://orthanc:8042;
            proxy_set_header Authorization \"\";
            proxy_http_version 1.1;
            proxy_buffering off;
            proxy_request_buffering off;
        }}
    }}
}}
"
    )
}

/// The output of the container, which nginx writes to stderr.
fn logs(container: &str) -> String {
    let out = Command::new("docker")
        .args(["logs", container])
        .output()
        .expect("the docker command runs");
    String::from_utf8_lossy(&out.stderr).into_owned()
}
