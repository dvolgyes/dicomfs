use std::{fmt, io, time::SystemTime};

use async_trait::async_trait;
use tokio::io::AsyncWrite;

use crate::{
    Instance, InstanceKey, Listing, Patient, PatientQuery, Series, Study, StudyQuery, Uid,
};

/// Identity of a configured backend: its kind and endpoint. Part of every cache key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BackendId(String);

impl BackendId {
    pub fn new(kind: &str, endpoint: &str) -> Self {
        Self(format!("{kind}:{endpoint}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BackendId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Failure of a backend operation.
#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("not found on the server")]
    NotFound,
    #[error("access denied by the server")]
    Unauthorized,
    #[error("request timed out")]
    Timeout,
    #[error("server unavailable: {0}")]
    Unavailable(String),
    #[error("response is larger than the configured limit")]
    TooLarge,
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("local I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Destination of fetched instance content.
pub type Sink<'a> = dyn AsyncWrite + Send + Unpin + 'a;

/// Read access to a DICOM archive, independent of the network protocol.
///
/// Implementations do not cache. Records with an invalid UID are skipped.
#[async_trait]
pub trait Backend: Send + Sync + fmt::Debug {
    fn id(&self) -> &BackendId;

    async fn patients(&self, q: &PatientQuery) -> Result<Listing<Patient>, BackendError>;

    async fn studies(&self, q: &StudyQuery) -> Result<Listing<Study>, BackendError>;

    async fn series(&self, study: &Uid) -> Result<Vec<Series>, BackendError>;

    async fn instances(&self, study: &Uid, series: &Uid) -> Result<Vec<Instance>, BackendError>;

    /// Writes the complete DICOM Part 10 file of an instance to `sink` and returns its size.
    async fn fetch(&self, key: &InstanceKey, sink: &mut Sink<'_>) -> Result<u64, BackendError>;
}

/// Source of the current time. Injected so that tests control time.
pub trait Clock: Send + Sync + fmt::Debug {
    fn now(&self) -> SystemTime;
}

/// The operating system clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}
