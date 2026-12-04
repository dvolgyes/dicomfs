//! The size limit of one instance from the server.

use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use crate::domain::{
    Backend, BackendError, BackendId, Instance, InstanceKey, Listing, Patient, PatientQuery,
    Series, Sink, Study, StudyQuery, Uid,
};
use async_trait::async_trait;
use tokio::io::AsyncWrite;

/// A backend whose instances fail with [`BackendError::TooLarge`] above `max` bytes. At most
/// `max` bytes of an instance reach the sink, so a large or hostile answer cannot fill memory.
#[derive(Debug)]
pub(crate) struct Limited {
    inner: Arc<dyn Backend>,
    max: u64,
}

impl Limited {
    pub(crate) fn new(inner: Arc<dyn Backend>, max: u64) -> Self {
        Self { inner, max }
    }
}

#[async_trait]
impl Backend for Limited {
    fn id(&self) -> &BackendId {
        self.inner.id()
    }

    async fn patients(&self, q: &PatientQuery) -> Result<Listing<Patient>, BackendError> {
        self.inner.patients(q).await
    }

    async fn studies(&self, q: &StudyQuery) -> Result<Listing<Study>, BackendError> {
        self.inner.studies(q).await
    }

    async fn series(&self, study: &Uid) -> Result<Vec<Series>, BackendError> {
        self.inner.series(study).await
    }

    async fn instances(&self, study: &Uid, series: &Uid) -> Result<Vec<Instance>, BackendError> {
        self.inner.instances(study, series).await
    }

    async fn fetch(&self, key: &InstanceKey, sink: &mut Sink<'_>) -> Result<u64, BackendError> {
        let mut capped = Capped {
            sink,
            left: self.max,
            over: false,
        };
        let r = self.inner.fetch(key, &mut capped).await;
        if capped.over {
            tracing::warn!(limit = self.max, "an instance is above the size limit");
            return Err(BackendError::TooLarge);
        }
        r
    }
}

/// Writes through to a sink while at most `left` bytes have passed; a write past them fails
/// and sets `over`.
struct Capped<'a, 'b> {
    sink: &'a mut Sink<'b>,
    left: u64,
    over: bool,
}

impl AsyncWrite for Capped<'_, '_> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        if buf.len() as u64 > this.left {
            this.over = true;
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "the instance is above the size limit",
            )));
        }
        let r = Pin::new(&mut *this.sink).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = r {
            this.left -= n as u64;
        }
        r
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.sink).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.sink).poll_shutdown(cx)
    }
}
