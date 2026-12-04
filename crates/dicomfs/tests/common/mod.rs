//! Server setup shared by the tests against Orthanc.

use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use dicomfs::dicomweb::DicomWeb;
use dicomfs::dimse::Dimse;
use dicomfs::domain::SystemClock;
use dicomfs::vfs::Options;
use dicomfs::{Policy, Settings, Uploading};
use dicomfs_harness::orthanc::{self, Orthanc};
use jiff::tz::TimeZone;

pub(crate) fn settings(upload: Option<Uploading>) -> Settings {
    Settings {
        tree: Options {
            limit: 100,
            years: 2023..=2024,
            tz: TimeZone::UTC,
            mounted: SystemTime::now(),
            yaml: None,
        },
        kernel_ttl: Duration::from_secs(1),
        max_idle: 1000,
        cache: Policy::default(),
        disk: None,
        clock: Arc::new(SystemClock),
        upload,
        read_ahead: 0,
        max_instance: 4096 << 20,
    }
}

pub(crate) fn dicomweb(server: &Orthanc) -> Arc<DicomWeb> {
    let backend = DicomWeb::new(dicomfs::dicomweb::Config {
        url: server.dicomweb().parse().expect("URL"),
        auth: None,
        timeout: Duration::from_secs(30),
        max_listing_bytes: 64 << 20,
        allow_insecure_http: false,
        ca: None,
        client_cert: None,
    })
    .expect("loopback http is allowed");
    Arc::new(backend)
}

pub(crate) fn dimse(server: &Orthanc) -> Arc<Dimse> {
    let (host, port) = server.dimse();
    let backend = Dimse::new(dicomfs::dimse::Config {
        host,
        port,
        called: orthanc::AE_TITLE.into(),
        calling: "DICOMFS".into(),
        timeout: Duration::from_secs(30),
        max_listing_bytes: 64 << 20,
        keep: dicomfs::dimse::KEEP,
        tls: None,
        identity: None,
        allow_insecure: false,
    })
    .expect("valid configuration");
    Arc::new(backend)
}
