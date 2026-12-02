use std::{collections::HashMap, sync::Mutex, time::Duration};

use async_trait::async_trait;
use dicomfs_core::{
    Backend, BackendError, BackendId, Instance, InstanceKey, Listing, Patient, PatientQuery,
    Series, Sink, Study, StudyQuery, Uid,
};
use jiff::civil::Date;
use tokio::io::AsyncWriteExt;

use crate::Archive;

/// A backend operation, for call counting and latency and failure injection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    Patients,
    Studies,
    Series,
    Instances,
    Fetch,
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

    /// Changes the server content, as an upload or deletion would.
    pub fn update(&self, f: impl FnOnce(&mut Archive)) {
        f(&mut self.lock().archive);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("fake backend lock")
    }

    async fn enter(&self, op: Op) -> Result<Archive, BackendError> {
        let delay = {
            let mut s = self.lock();
            *s.calls.entry(op).or_default() += 1;
            s.latency.get(&op).copied()
        };
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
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

fn full_date(s: &str) -> Option<Date> {
    if s.len() != 8 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Date::new(
        s[..4].parse().ok()?,
        s[4..6].parse().ok()?,
        s[6..].parse().ok()?,
    )
    .ok()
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
        let matching = studies
            .into_iter()
            .filter(|s| q.uid.as_ref().is_none_or(|u| *u == s.uid))
            .filter(|s| q.patient.as_ref().is_none_or(|p| *p == s.patient))
            .filter(|s| {
                q.dates.is_none_or(|r| {
                    s.at.date
                        .as_deref()
                        .and_then(full_date)
                        .is_some_and(|d| r.contains(d))
                })
            })
            .collect();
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
