use std::{collections::HashMap, sync::Mutex, time::Duration};

use crate::domain::{
    Backend, BackendError, BackendId, Instance, InstanceKey, Item, Listing, Patient, PatientQuery,
    Receipt, Series, Sink, Source, Study, StudyQuery, Uid, Upload, UploadError,
};
use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::testkit::Archive;

/// A backend operation, for call counting and latency and failure injection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    Patients,
    Studies,
    Series,
    Instances,
    Fetch,
    Store,
}

/// In-memory backend over an [`Archive`], with call counters and injected latency and failures.
#[derive(Debug)]
pub struct FakeBackend {
    id: BackendId,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    archive: Archive,
    calls: HashMap<Op, usize>,
    latency: HashMap<Op, Duration>,
    failures: HashMap<Op, fn() -> BackendError>,
    refusal: Option<fn() -> UploadError>,
}

impl FakeBackend {
    pub fn new(archive: Archive) -> Self {
        Self {
            id: BackendId::new("fake", "memory"),
            state: Mutex::new(State {
                archive,
                ..State::default()
            }),
        }
    }

    /// Number of calls of `op` so far.
    pub fn calls(&self, op: Op) -> usize {
        self.lock().calls.get(&op).copied().unwrap_or(0)
    }

    /// Delays every later call of `op` by `d` (Tokio time, so paused-time tests stay fast).
    pub fn set_latency(&self, op: Op, d: Duration) {
        self.lock().latency.insert(op, d);
    }

    /// Makes every later call of `op` fail, after its latency, with the error `e` makes.
    /// `None` ends the failures.
    pub fn set_failure(&self, op: Op, e: Option<fn() -> BackendError>) {
        let mut s = self.lock();
        match e {
            Some(e) => s.failures.insert(op, e),
            None => s.failures.remove(&op),
        };
    }

    /// Makes every later store fail, after its latency, with the error `e` makes, and store
    /// nothing. `None` ends the failures.
    pub fn set_refusal(&self, e: Option<fn() -> UploadError>) {
        self.lock().refusal = e;
    }

    /// Changes the server content, as an upload or deletion would.
    pub fn update(&self, f: impl FnOnce(&mut Archive)) {
        f(&mut self.lock().archive);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("fake backend lock")
    }

    async fn count(&self, op: Op) {
        let delay = {
            let mut s = self.lock();
            *s.calls.entry(op).or_default() += 1;
            s.latency.get(&op).copied()
        };
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
    }

    async fn enter(&self, op: Op) -> Result<Archive, BackendError> {
        self.count(op).await;
        let s = self.lock();
        match s.failures.get(&op) {
            Some(e) => Err(e()),
            None => Ok(s.archive.clone()),
        }
    }
}

fn limited<T>(mut items: Vec<T>, limit: usize) -> Listing<T> {
    let truncated = items.len() > limit;
    items.truncate(limit);
    Listing { items, truncated }
}

#[async_trait]
impl Backend for FakeBackend {
    fn id(&self) -> &BackendId {
        &self.id
    }

    async fn patients(&self, q: &PatientQuery) -> Result<Listing<Patient>, BackendError> {
        let studies = limited(self.enter(Op::Patients).await?.studies(), q.limit);
        Ok(Listing {
            items: Patient::from_studies(&studies.items),
            truncated: studies.truncated,
        })
    }

    async fn studies(&self, q: &StudyQuery) -> Result<Listing<Study>, BackendError> {
        let studies = self.enter(Op::Studies).await?.studies();
        let matching = studies.into_iter().filter(|s| q.accepts(s)).collect();
        Ok(limited(matching, q.limit))
    }

    async fn series(&self, study: &Uid) -> Result<Vec<Series>, BackendError> {
        Ok(self.enter(Op::Series).await?.series(study))
    }

    async fn instances(&self, study: &Uid, series: &Uid) -> Result<Vec<Instance>, BackendError> {
        Ok(self.enter(Op::Instances).await?.instances(study, series))
    }

    async fn fetch(&self, key: &InstanceKey, sink: &mut Sink<'_>) -> Result<u64, BackendError> {
        let content = self
            .enter(Op::Fetch)
            .await?
            .content(key)
            .ok_or(BackendError::NotFound)?;
        sink.write_all(&content).await?;
        sink.flush().await?;
        Ok(content.len() as u64)
    }
}

#[async_trait]
impl Upload for FakeBackend {
    async fn store(&self, file: &mut Source<'_>, _item: &Item) -> Result<Receipt, UploadError> {
        self.count(Op::Store).await;
        let mut content = Vec::new();
        file.read_to_end(&mut content).await?;
        let mut s = self.lock();
        if let Some(e) = s.refusal {
            return Err(e());
        }
        s.archive.insert(content).map_err(UploadError::Refused)?;
        Ok(Receipt::default())
    }
}
