//! The caching decorator.

use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll},
    time::SystemTime,
};

use async_trait::async_trait;
use dicomfs_core::{
    Backend, BackendError, BackendId, Clock, Instance, InstanceKey, Listing, Patient, PatientQuery,
    Series, Sink, Study, StudyQuery, Uid,
};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::{
    activity::{Activity, Class, Scope, print},
    policy::Policy,
    store::{Entry, Key, Store, Value},
};

/// A backend that answers from memory while an answer is valid. See the crate documentation.
#[derive(Debug)]
pub struct CachedBackend {
    inner: Arc<dyn Backend>,
    clock: Arc<dyn Clock>,
    policy: Policy,
    store: Store,
    activity: Mutex<Activity>,
}

/// A listing type the store holds.
trait Answer: Clone {
    fn wrap(a: Arc<Self>) -> Value;
    fn unwrap(v: Value) -> Option<Arc<Self>>;
}

macro_rules! answer {
    ($t:ty, $v:ident) => {
        impl Answer for $t {
            fn wrap(a: Arc<Self>) -> Value {
                Value::$v(a)
            }

            fn unwrap(v: Value) -> Option<Arc<Self>> {
                match v {
                    Value::$v(a) => Some(a),
                    _ => None,
                }
            }
        }
    };
}

answer!(Listing<Patient>, Patients);
answer!(Listing<Study>, Studies);
answer!(Vec<Series>, Series);
answer!(Vec<Instance>, Instances);

impl CachedBackend {
    pub fn new(inner: Arc<dyn Backend>, policy: Policy, clock: Arc<dyn Clock>) -> Self {
        Self {
            store: Store::new(policy.memory_max, policy.memory_max_item),
            inner,
            clock,
            policy,
            activity: Mutex::default(),
        }
    }

    /// Answers `key` from memory while valid, otherwise from `load`, one request at a time.
    async fn load<T: Answer>(
        &self,
        key: Key,
        load: impl Future<Output = Result<T, BackendError>>,
    ) -> Result<T, BackendError> {
        if let Some(a) = self.fresh(&key).and_then(T::unwrap) {
            return Ok((*a).clone());
        }
        let _turn = self.store.turn(&key).await;
        if let Some(a) = self.fresh(&key).and_then(T::unwrap) {
            return Ok((*a).clone());
        }
        let a = Arc::new(load.await?);
        let value = T::wrap(Arc::clone(&a));
        let at = self.clock.now();
        let version = self.observe(&key, &value, at);
        self.store.put(key, Entry { value, at, version });
        Ok(Arc::unwrap_or_clone(a))
    }

    /// The stored answer of `key`, if it is still valid now.
    fn fresh(&self, key: &Key) -> Option<Value> {
        let e = self.store.get(key)?;
        let now = self.clock.now();
        let age = now.duration_since(e.at).unwrap_or_default();
        let p = &self.policy;
        let valid = match key.class() {
            Class::Lasting => true,
            Class::Global => age < p.global_ttl,
            Class::Scoped(s) => {
                let a = self.activity();
                let ttl = if a.quiet(&s, p.quiet_window, now) {
                    p.quiet_ttl
                } else {
                    p.active_ttl
                };
                e.version == a.version(&s) && age < ttl
            }
        };
        valid.then_some(e.value)
    }

    /// Updates the activity records from a new answer and returns the version to store it with.
    fn observe(&self, key: &Key, value: &Value, now: SystemTime) -> u64 {
        let mut a = self.activity();
        match value {
            Value::Studies(l) => {
                for s in &l.items {
                    a.owner(&s.uid, &s.patient);
                    let counts = (s.series_count, s.instance_count);
                    a.counted(&Scope::Study(s.uid.clone()), counts, now);
                }
            }
            Value::Series(l) => {
                if let Key::Series(study) = key {
                    for se in l.iter() {
                        let scope = Scope::Series(study.clone(), se.uid.clone());
                        a.counted(&scope, (None, se.instance_count), now);
                    }
                }
            }
            Value::Instances(l) => self.revise(l),
            Value::Patients(_) | Value::Content(_) => {}
        }
        if let Some(s) = key.children() {
            a.listed(&s, fingerprint(value), now);
        }
        match key.class() {
            Class::Scoped(s) => a.version(&s),
            Class::Global | Class::Lasting => 0,
        }
    }

    /// Drops content fetched under an instance record that differs from the listed one.
    fn revise(&self, items: &[Instance]) {
        for i in items {
            let k = Key::Content(i.key.clone());
            if self.store.peek(&k).is_some_and(|e| e.version != print(i)) {
                self.store.remove(&k);
            }
        }
    }

    /// Fingerprint of the stored record of an instance, or 0 when no stored listing holds it.
    fn record(&self, key: &InstanceKey) -> u64 {
        let listing = Key::Instances(key.study.clone(), key.series.clone());
        match self.store.peek(&listing).map(|e| e.value) {
            Some(Value::Instances(l)) => l.iter().find(|i| i.key == *key).map_or(0, print),
            _ => 0,
        }
    }

    /// Writes stored content of `key` to `sink` and returns its size, if stored.
    async fn copy(&self, key: &Key, sink: &mut Sink<'_>) -> Result<Option<u64>, BackendError> {
        let Some(Value::Content(c)) = self.fresh(key) else {
            return Ok(None);
        };
        sink.write_all(&c).await?;
        sink.flush().await?;
        Ok(Some(c.len() as u64))
    }

    fn activity(&self) -> MutexGuard<'_, Activity> {
        self.activity.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn fingerprint(v: &Value) -> u64 {
    match v {
        Value::Patients(l) => print(&l.items),
        Value::Studies(l) => print(&l.items),
        Value::Series(l) => print(l),
        Value::Instances(l) => print(l),
        Value::Content(c) => print(c),
    }
}

#[async_trait]
impl Backend for CachedBackend {
    fn id(&self) -> &BackendId {
        self.inner.id()
    }

    async fn patients(&self, q: &PatientQuery) -> Result<Listing<Patient>, BackendError> {
        self.load(Key::Patients(q.clone()), self.inner.patients(q))
            .await
    }

    async fn studies(&self, q: &StudyQuery) -> Result<Listing<Study>, BackendError> {
        self.load(Key::Studies(q.clone()), self.inner.studies(q))
            .await
    }

    async fn series(&self, study: &Uid) -> Result<Vec<Series>, BackendError> {
        self.load(Key::Series(study.clone()), self.inner.series(study))
            .await
    }

    async fn instances(&self, study: &Uid, series: &Uid) -> Result<Vec<Instance>, BackendError> {
        let key = Key::Instances(study.clone(), series.clone());
        self.load(key, self.inner.instances(study, series)).await
    }

    /// Content larger than the item limit passes through, and concurrent requests for it
    /// then fetch one after another.
    async fn fetch(&self, key: &InstanceKey, sink: &mut Sink<'_>) -> Result<u64, BackendError> {
        let k = Key::Content(key.clone());
        if let Some(n) = self.copy(&k, sink).await? {
            return Ok(n);
        }
        let _turn = self.store.turn(&k).await;
        if let Some(n) = self.copy(&k, sink).await? {
            return Ok(n);
        }
        let mut tee = Tee {
            sink,
            copy: Some(Vec::new()),
            room: usize::try_from(self.store.room()).unwrap_or(usize::MAX),
        };
        let n = self.inner.fetch(key, &mut tee).await?;
        if let Some(c) = tee.copy {
            let entry = Entry {
                value: Value::Content(c.into()),
                at: self.clock.now(),
                version: self.record(key),
            };
            self.store.put(k, entry);
        }
        Ok(n)
    }
}

/// Writes through to a sink and keeps a copy while the copy fits in `room` bytes.
struct Tee<'a, 'b> {
    sink: &'a mut Sink<'b>,
    copy: Option<Vec<u8>>,
    room: usize,
}

impl AsyncWrite for Tee<'_, '_> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        let r = Pin::new(&mut *this.sink).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = r {
            if this.copy.as_ref().is_some_and(|c| c.len() + n > this.room) {
                this.copy = None;
            }
            if let Some(c) = &mut this.copy {
                c.extend_from_slice(&buf[..n]);
            }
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dicom_core::{DataElement, PrimitiveValue, VR};
    use dicom_dictionary_std::tags;
    use dicom_object::OpenFileOptions;
    use dicomfs_core::PatientKey;
    use dicomfs_testkit::{Archive, FakeBackend, FakeClock, Op};
    use tokio::task::JoinSet;

    use super::*;
    use crate::store::OVERHEAD;

    const MINUTE: Duration = Duration::from_mins(1);
    const HOUR: Duration = Duration::from_hours(1);
    const SECOND: Duration = Duration::from_secs(1);

    struct Rig {
        fake: Arc<FakeBackend>,
        clock: Arc<FakeClock>,
        cache: Arc<CachedBackend>,
        patient: PatientKey,
        study: Uid,
        series: Uid,
    }

    /// A cache over the standard fixture, with the first series of two or more instances.
    fn rig(policy: Policy) -> Rig {
        let archive = Archive::standard();
        let (patient, study, series) = archive
            .studies()
            .into_iter()
            .find_map(|s| {
                let se = archive
                    .series(&s.uid)
                    .into_iter()
                    .find(|se| se.instance_count >= Some(2))?;
                Some((s.patient, s.uid, se.uid))
            })
            .expect("the fixture has a series of two instances");
        let fake = Arc::new(FakeBackend::new(archive));
        let clock = Arc::new(FakeClock::default());
        let inner: Arc<dyn Backend> = fake.clone();
        let cache = Arc::new(CachedBackend::new(inner, policy, clock.clone()));
        Rig {
            fake,
            clock,
            cache,
            patient,
            study,
            series,
        }
    }

    impl Rig {
        async fn instances(&self) -> Vec<Instance> {
            self.cache
                .instances(&self.study, &self.series)
                .await
                .expect("instances")
        }

        async fn series(&self) {
            self.cache.series(&self.study).await.expect("series");
        }

        async fn studies_of_patient(&self) {
            let q = StudyQuery {
                patient: Some(self.patient.clone()),
                ..StudyQuery::all(100)
            };
            self.cache.studies(&q).await.expect("studies");
        }

        async fn fetch(&self, key: &InstanceKey) -> Vec<u8> {
            let mut out = Vec::new();
            let n = self.cache.fetch(key, &mut out).await.expect("fetch");
            assert_eq!(n, out.len() as u64);
            out
        }

        /// Deletes the last instance of the series on the server.
        fn delete_one(&self) {
            let a = Archive::standard();
            let last = a
                .instances(&self.study, &self.series)
                .pop()
                .expect("instance");
            self.fake.update(|a| assert!(a.remove(&last.key)));
        }

        fn wait(&self, d: Duration) {
            self.clock.advance(d);
        }
    }

    #[tokio::test]
    async fn global_listings_live_for_the_global_ttl_from_completion() {
        let r = rig(Policy::default());
        let all = StudyQuery::all(100);
        r.cache.studies(&all).await.expect("studies");
        r.wait(Duration::from_secs(119));
        r.cache.studies(&all).await.expect("studies");
        assert_eq!(r.fake.calls(Op::Studies), 1);
        r.wait(SECOND);
        r.cache.studies(&all).await.expect("studies");
        assert_eq!(r.fake.calls(Op::Studies), 2);
        r.cache
            .patients(&PatientQuery { limit: 100 })
            .await
            .expect("p");
        r.wait(2 * MINUTE);
        r.cache
            .patients(&PatientQuery { limit: 100 })
            .await
            .expect("p");
        assert_eq!(r.fake.calls(Op::Patients), 2);
    }

    #[tokio::test]
    async fn active_scoped_listings_live_for_the_active_ttl() {
        let r = rig(Policy::default());
        r.series().await;
        r.wait(Duration::from_secs(59));
        r.series().await;
        assert_eq!(r.fake.calls(Op::Series), 1);
        r.wait(SECOND);
        r.series().await;
        assert_eq!(r.fake.calls(Op::Series), 2);
    }

    #[tokio::test]
    async fn a_scope_is_active_until_one_window_after_its_first_listing() {
        let r = rig(Policy::default());
        r.series().await;
        r.wait(Duration::from_secs(3539));
        r.series().await;
        r.wait(MINUTE);
        r.series().await;
        assert_eq!(
            r.fake.calls(Op::Series),
            3,
            "at 59:59 a 60 s old answer is stale"
        );
    }

    #[tokio::test]
    async fn a_quiet_scope_keeps_its_listings_for_the_quiet_ttl() {
        let r = rig(Policy::default());
        r.series().await;
        r.wait(Duration::from_mins(59));
        r.series().await;
        r.wait(MINUTE);
        r.series().await;
        assert_eq!(r.fake.calls(Op::Series), 2, "at 60:00 the scope is quiet");
        r.wait(Duration::from_secs(3539));
        r.series().await;
        assert_eq!(r.fake.calls(Op::Series), 2);
        r.wait(SECOND);
        r.series().await;
        assert_eq!(r.fake.calls(Op::Series), 3);
    }

    #[tokio::test]
    async fn a_changed_listing_makes_a_quiet_scope_active_again() {
        let r = rig(Policy::default());
        r.instances().await;
        r.wait(HOUR);
        r.instances().await;
        r.delete_one();
        r.wait(HOUR);
        let after = r.instances().await;
        r.wait(MINUTE);
        let again = r.instances().await;
        assert_eq!(r.fake.calls(Op::Instances), 4);
        assert_eq!(after, again);
    }

    #[tokio::test]
    async fn a_change_below_makes_the_enclosing_listings_stale() {
        let r = rig(Policy::default());
        r.instances().await;
        r.wait(MINUTE / 2);
        r.series().await;
        r.studies_of_patient().await;
        r.delete_one();
        r.wait(MINUTE / 2);
        r.instances().await;
        r.series().await;
        r.studies_of_patient().await;
        assert_eq!(r.fake.calls(Op::Series), 2);
        assert_eq!(r.fake.calls(Op::Studies), 2);
    }

    #[tokio::test]
    async fn a_changed_count_in_a_parent_listing_makes_the_child_listing_stale() {
        let r = rig(Policy::default());
        r.series().await;
        r.wait(MINUTE / 2);
        r.instances().await;
        r.delete_one();
        r.wait(MINUTE / 2);
        r.series().await;
        let now = r.instances().await;
        assert_eq!(r.fake.calls(Op::Instances), 2);
        let a = Archive::standard();
        assert_eq!(now.len() + 1, a.instances(&r.study, &r.series).len());
    }

    #[tokio::test]
    async fn errors_are_not_kept() {
        let r = rig(Policy::default());
        r.fake
            .set_failure(Op::Series, Some(|| BackendError::Timeout));
        assert!(r.cache.series(&r.study).await.is_err());
        r.fake.set_failure(Op::Series, None);
        r.series().await;
        r.series().await;
        assert_eq!(r.fake.calls(Op::Series), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_requests_share_one_backend_call() {
        let r = rig(Policy::default());
        let key = Archive::standard().keys().remove(0);
        r.fake.set_latency(Op::Series, Duration::from_millis(100));
        r.fake.set_latency(Op::Fetch, Duration::from_millis(100));
        let mut tasks = JoinSet::new();
        for _ in 0..50 {
            let (c, study, key) = (r.cache.clone(), r.study.clone(), key.clone());
            tasks.spawn(async move {
                c.series(&study).await.expect("series");
                let mut out = Vec::new();
                c.fetch(&key, &mut out).await.expect("fetch");
                out.len()
            });
        }
        let sizes = tasks.join_all().await;
        assert_eq!(r.fake.calls(Op::Series), 1);
        assert_eq!(r.fake.calls(Op::Fetch), 1);
        assert!(sizes.iter().all(|n| *n == sizes[0] && *n > 0));
    }

    #[tokio::test]
    async fn content_is_kept_without_time_limit() {
        let r = rig(Policy::default());
        let a = Archive::standard();
        let key = a.keys().remove(0);
        assert_eq!(r.fetch(&key).await, *a.content(&key).expect("content"));
        r.wait(HOUR * 24 * 365);
        assert_eq!(r.fetch(&key).await, *a.content(&key).expect("content"));
        assert_eq!(r.fake.calls(Op::Fetch), 1);
    }

    #[tokio::test]
    async fn content_above_the_item_limit_passes_through() {
        let a = Archive::standard();
        let key = a.keys().remove(0);
        let size = a.content(&key).expect("content").len() as u64;
        let r = rig(Policy {
            memory_max_item: OVERHEAD + size - 1,
            ..Policy::default()
        });
        assert_eq!(r.fetch(&key).await, *a.content(&key).expect("content"));
        assert_eq!(r.fetch(&key).await, *a.content(&key).expect("content"));
        assert_eq!(r.fake.calls(Op::Fetch), 2);
    }

    #[tokio::test]
    async fn memory_pressure_evicts_the_least_recently_used_content() {
        let a = Archive::standard();
        let (k0, k1) = (a.keys().remove(0), a.keys().remove(1));
        let size = |k| a.content(k).expect("content").len() as u64;
        let r = rig(Policy {
            memory_max: 2 * OVERHEAD + size(&k0) + size(&k1) - 1,
            ..Policy::default()
        });
        r.fetch(&k0).await;
        r.fetch(&k1).await;
        r.fetch(&k1).await;
        assert_eq!(r.fake.calls(Op::Fetch), 2);
        r.fetch(&k0).await;
        assert_eq!(r.fake.calls(Op::Fetch), 3);
    }

    /// The Part 10 file `file` with a different `InstanceNumber`.
    fn renumbered(file: &[u8]) -> Vec<u8> {
        let mut o = OpenFileOptions::new()
            .from_reader(&file[128..])
            .expect("fixture parses");
        o.put(DataElement::new(
            tags::INSTANCE_NUMBER,
            VR::IS,
            PrimitiveValue::from("99"),
        ));
        let mut out = Vec::new();
        o.write_all(&mut out).expect("writing to memory succeeds");
        out
    }

    #[tokio::test]
    async fn a_changed_instance_record_drops_its_content() {
        let r = rig(Policy::default());
        let listed = r.instances().await;
        let (changed, same) = (&listed[0].key, &listed[1].key);
        r.fetch(changed).await;
        r.fetch(same).await;
        let file = Archive::standard().content(changed).expect("content");
        let new = renumbered(&file);
        r.fake
            .update(|a| assert_eq!(a.insert(new.clone()).as_ref(), Ok(changed)));
        r.wait(MINUTE);
        r.instances().await;
        assert_eq!(r.fetch(changed).await, new);
        r.fetch(same).await;
        assert_eq!(r.fake.calls(Op::Fetch), 3);
    }
}
