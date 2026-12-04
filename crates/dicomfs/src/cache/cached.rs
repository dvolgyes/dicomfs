//! The caching decorator.

use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll},
    time::SystemTime,
};

use crate::domain::{
    Backend, BackendError, BackendId, Blob, Clock, Instance, InstanceKey, Item, Listing, Patient,
    PatientQuery, Series, Sink, Study, StudyQuery, Uid,
};
use async_trait::async_trait;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::cache::{
    activity::{Activity, Class, Scope, print},
    disk::{Disk, Meta},
    policy::Policy,
    store::{Entry, Key, Store, Value},
};

/// A backend that answers from memory while an answer is valid. See the module documentation.
#[derive(Debug)]
pub struct CachedBackend {
    inner: Arc<dyn Backend>,
    clock: Arc<dyn Clock>,
    policy: Policy,
    store: Store,
    activity: Mutex<Activity>,
    disk: Option<Arc<Disk>>,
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
            disk: None,
        }
    }

    /// Adds a disk tier. Content and the listings of quiet scopes then outlive the mount.
    #[must_use]
    pub fn with_disk(mut self, disk: Disk) -> Self {
        self.disk = Some(Arc::new(disk));
        self
    }

    /// Records that `item` was stored on the server.
    ///
    /// Every listing that can hold it is fetched again, its series, study and patient become
    /// active, and its content is fetched again. A listing whose request was in flight is
    /// returned but not kept.
    pub async fn stored(&self, item: &Item) {
        self.activity()
            .stored(&item.key, &item.patient, self.clock.now());
        let k = Key::Content(item.key.clone());
        let _turn = self.store.turn(&k).await;
        self.store.remove(&k);
        self.discard(&k).await;
    }

    /// Answers `key` from memory or disk while valid, otherwise from `load`, one request at
    /// a time.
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
        self.recall(&key).await;
        if let Some(a) = self.fresh(&key).and_then(T::unwrap) {
            return Ok((*a).clone());
        }
        let epoch = self.activity().epoch();
        let a = Arc::new(load.await?);
        let value = T::wrap(Arc::clone(&a));
        let at = self.clock.now();
        let version = self.observe(&key, &value, at);
        if self.activity().epoch() != epoch {
            return Ok(Arc::unwrap_or_clone(a));
        }
        self.store.put(
            key.clone(),
            Entry {
                value: value.clone(),
                at,
                version,
            },
        );
        if let Class::Scoped(s) = key.class() {
            let quiet = {
                let a = self.activity();
                a.quiet(&s, self.policy.quiet_window, at)
                    .then(|| a.snapshot(&s))
                    .flatten()
            };
            if let Some(snapshot) = quiet {
                let meta = Meta {
                    at,
                    version: 0,
                    scope: Some(snapshot),
                };
                self.keep(key, meta, value).await;
            }
        }
        Ok(Arc::unwrap_or_clone(a))
    }

    /// Moves the disk listing of a scoped `key` into memory, with the activity record kept
    /// with it, when it agrees with what this run has seen. Its validity is then decided as
    /// for any stored answer.
    async fn recall(&self, key: &Key) {
        let Class::Scoped(s) = key.class() else {
            return;
        };
        let Some((meta, bytes)) = self.shelf(key).await else {
            return;
        };
        let (Some(snapshot), Some(value)) = (meta.scope, Value::decode(key, bytes)) else {
            self.discard(key).await;
            return;
        };
        let now = self.clock.now();
        if !self.activity().recall(&s, &snapshot, now) {
            return;
        }
        let version = self.observe(key, &value, now);
        let at = meta.at;
        self.store.put(key.clone(), Entry { value, at, version });
    }

    /// The content of `key` from disk, kept in memory, if disk holds it, within the disk
    /// validity and under the current instance record.
    async fn unshelve(&self, key: &Key) -> Option<Blob> {
        let disk = self.disk.as_ref()?;
        let (meta, bytes) = self.shelf(key).await?;
        let age = self.clock.now().duration_since(meta.at).unwrap_or_default();
        let record = match key {
            Key::Content(k) => self.record(k),
            _ => 0,
        };
        let stale = record != 0 && meta.version != 0 && record != meta.version;
        if age >= disk.blob_ttl() || stale {
            self.discard(key).await;
            return None;
        }
        let blob = Arc::new(bytes);
        let entry = Entry {
            value: Value::Content(Arc::clone(&blob)),
            at: meta.at,
            version: meta.version,
        };
        self.store.put(key.clone(), entry);
        Some(blob)
    }

    /// The disk entry of `key`, if a disk tier holds a valid one.
    async fn shelf(&self, key: &Key) -> Option<(Meta, Vec<u8>)> {
        let disk = Arc::clone(self.disk.as_ref()?);
        let key = key.clone();
        tokio::task::spawn_blocking(move || disk.get(&key))
            .await
            .ok()
            .flatten()
    }

    /// Writes `value` to the disk tier, if there is one. A failure costs only the copy.
    async fn keep(&self, key: Key, meta: Meta, value: Value) {
        let Some(disk) = self.disk.clone() else {
            return;
        };
        let write = move || {
            let encoded;
            let payload = match &value {
                Value::Content(c) => &c[..],
                v => {
                    encoded = v.encode().ok_or_else(|| io::Error::other("unencodable"))?;
                    &encoded[..]
                }
            };
            disk.put(&key, meta, payload)
        };
        match tokio::task::spawn_blocking(write).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(error = %e, "cannot write to the disk cache"),
            Err(e) => tracing::warn!(error = %e, "disk cache write task failed"),
        }
    }

    async fn discard(&self, key: &Key) {
        if let Some(disk) = self.disk.clone() {
            let key = key.clone();
            let _ = tokio::task::spawn_blocking(move || disk.remove(&key)).await;
        }
    }

    /// The stored answer of `key`, if it is still valid now.
    fn fresh(&self, key: &Key) -> Option<Value> {
        let e = self.store.get(key)?;
        let now = self.clock.now();
        let age = now.duration_since(e.at).unwrap_or_default();
        let p = &self.policy;
        let valid = match key.class() {
            Class::Lasting => true,
            Class::Global => e.version == self.activity().epoch() && age < p.global_ttl,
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
            Class::Global => a.epoch(),
            Class::Lasting => 0,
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

    /// The content of `key` held in memory, if valid.
    fn held(&self, key: &Key) -> Option<Blob> {
        match self.fresh(key)? {
            Value::Content(c) => Some(c),
            _ => None,
        }
    }

    /// Keeps content of `key` that the server returned, in memory and on disk.
    async fn hold(&self, k: Key, key: &InstanceKey, blob: Blob) {
        let value = Value::Content(blob);
        let meta = Meta {
            at: self.clock.now(),
            version: self.record(key),
            scope: None,
        };
        let entry = Entry {
            value: value.clone(),
            at: meta.at,
            version: meta.version,
        };
        self.store.put(k.clone(), entry);
        self.keep(k, meta, value).await;
    }

    fn activity(&self) -> MutexGuard<'_, Activity> {
        self.activity.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Fetches the content of `key` into memory before a reader asks for it, and returns
    /// whether memory holds it. Content larger than the item limit is not kept: its
    /// transfer stops at the limit. A reader that asks during the transfer waits for it.
    pub async fn prefetch(&self, key: &InstanceKey) -> Result<bool, BackendError> {
        let k = Key::Content(key.clone());
        if self.held(&k).is_some() {
            return Ok(true);
        }
        let _turn = self.store.turn(&k).await;
        if self.held(&k).is_some() || self.unshelve(&k).await.is_some() {
            return Ok(true);
        }
        let mut copy = Capped {
            data: Vec::new(),
            room: usize::try_from(self.store.room()).unwrap_or(usize::MAX),
            over: false,
        };
        match self.inner.fetch(key, &mut copy).await {
            Ok(_) => {
                let mut c = copy.data;
                c.shrink_to_fit();
                self.hold(k, key, Arc::new(c)).await;
                Ok(true)
            }
            Err(_) if copy.over => Ok(false),
            Err(e) => Err(e),
        }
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
        if let Some(c) = self.held(&k) {
            return write(&c, sink).await;
        }
        let _turn = self.store.turn(&k).await;
        if let Some(c) = self.held(&k) {
            return write(&c, sink).await;
        }
        if let Some(c) = self.unshelve(&k).await {
            return write(&c, sink).await;
        }
        let mut tee = Tee {
            sink,
            copy: Some(Vec::new()),
            room: usize::try_from(self.store.room()).unwrap_or(usize::MAX),
        };
        let n = self.inner.fetch(key, &mut tee).await?;
        if let Some(mut c) = tee.copy {
            c.shrink_to_fit();
            self.hold(k, key, Arc::new(c)).await;
        }
        Ok(n)
    }

    /// Content larger than the item limit is fetched for each call, and concurrent requests
    /// for it then fetch one after another.
    async fn blob(&self, key: &InstanceKey) -> Result<Blob, BackendError> {
        let k = Key::Content(key.clone());
        if let Some(c) = self.held(&k) {
            return Ok(c);
        }
        let _turn = self.store.turn(&k).await;
        if let Some(c) = self.held(&k) {
            return Ok(c);
        }
        if let Some(c) = self.unshelve(&k).await {
            return Ok(c);
        }
        let c = self.inner.blob(key).await?;
        if c.len() as u64 <= self.store.room() {
            self.hold(k, key, Arc::clone(&c)).await;
        }
        Ok(c)
    }
}

async fn write(c: &[u8], sink: &mut Sink<'_>) -> Result<u64, BackendError> {
    sink.write_all(c).await?;
    sink.flush().await?;
    Ok(c.len() as u64)
}

/// Collects at most `room` bytes; a write past them fails and sets `over`.
struct Capped {
    data: Vec<u8>,
    room: usize,
    over: bool,
}

impl AsyncWrite for Capped {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.data.len() + buf.len() > self.room {
            self.over = true;
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "content above the item limit",
            )));
        }
        self.data.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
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
    use std::{path::Path, time::Duration};

    use crate::domain::{PatientKey, Upload, validate};
    use crate::testkit::{Archive, FakeBackend, FakeClock, Op};
    use dicom_core::{DataElement, PrimitiveValue, VR};
    use dicom_dictionary_std::tags;
    use dicom_object::OpenFileOptions;
    use tokio::task::JoinSet;

    use super::*;
    use crate::cache::{DiskOptions, store::OVERHEAD};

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
    async fn held_content_is_shared_without_a_copy() {
        let r = rig(Policy::default());
        let a = Archive::standard();
        let (k0, k1) = (a.keys().remove(0), a.keys().remove(1));
        let first = r.cache.blob(&k0).await.expect("blob");
        assert_eq!(*first, *a.content(&k0).expect("content"));
        let again = r.cache.blob(&k0).await.expect("blob");
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(r.fetch(&k0).await, *first);
        let streamed = r.fetch(&k1).await;
        let held = r.cache.blob(&k1).await.expect("blob");
        assert_eq!(*held, streamed);
        assert!(Arc::ptr_eq(&held, &r.cache.blob(&k1).await.expect("blob")));
        assert_eq!(r.fake.calls(Op::Fetch), 2);
    }

    #[tokio::test]
    async fn content_above_the_item_limit_is_fetched_for_each_blob() {
        let a = Archive::standard();
        let key = a.keys().remove(0);
        let size = a.content(&key).expect("content").len() as u64;
        let r = rig(Policy {
            memory_max_item: OVERHEAD + size - 1,
            ..Policy::default()
        });
        let first = r.cache.blob(&key).await.expect("blob");
        let again = r.cache.blob(&key).await.expect("blob");
        assert_eq!(*first, *a.content(&key).expect("content"));
        assert_eq!(*again, *first);
        assert!(!Arc::ptr_eq(&first, &again));
        assert_eq!(r.fake.calls(Op::Fetch), 2);
    }

    #[tokio::test]
    async fn a_stored_instance_gets_a_new_blob() {
        let r = rig(Policy::default());
        let a = Archive::standard();
        let key = a.keys().remove(0);
        let first = r.cache.blob(&key).await.expect("blob");
        let item = validate(std::io::Cursor::new(&first[..]), u64::MAX).expect("valid");
        r.cache.stored(&item).await;
        let again = r.cache.blob(&key).await.expect("blob");
        assert!(!Arc::ptr_eq(&first, &again));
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

    const DAY: Duration = Duration::from_hours(24);

    impl Rig {
        /// Replaces the cache by a new one with a disk tier in `root`, over the same server
        /// and clock, as a remount does.
        fn remount(&mut self, root: &Path) {
            let o = DiskOptions {
                dir: root.join("cache"),
                max: 1 << 30,
                blob_ttl: DAY * 30,
            };
            let disk = Disk::open(&o, self.fake.id()).expect("private root");
            let inner: Arc<dyn Backend> = self.fake.clone();
            let cache = CachedBackend::new(inner, Policy::default(), self.clock.clone());
            self.cache = Arc::new(cache.with_disk(disk));
        }
    }

    /// The entry files below `dir`.
    fn stored(dir: &Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).expect("read_dir") {
            let p = e.expect("entry").path();
            if p.is_dir() {
                out.extend(stored(&p));
            } else {
                out.push(p);
            }
        }
        out
    }

    fn disk_rig() -> (Rig, tempfile::TempDir) {
        let root = tempfile::tempdir().expect("temp dir");
        let mut r = rig(Policy::default());
        r.remount(root.path());
        (r, root)
    }

    #[tokio::test]
    async fn a_remount_serves_content_and_quiet_listings_from_disk() {
        let (mut r, root) = disk_rig();
        let key = r.instances().await[0].key.clone();
        let content = r.fetch(&key).await;
        r.wait(HOUR);
        let listed = r.instances().await;
        r.remount(root.path());
        assert_eq!(r.instances().await, listed);
        assert_eq!(r.fetch(&key).await, content);
        assert_eq!(r.fake.calls(Op::Instances), 2);
        assert_eq!(r.fake.calls(Op::Fetch), 1);
        r.wait(HOUR);
        r.instances().await;
        assert_eq!(
            r.fake.calls(Op::Instances),
            3,
            "the quiet TTL runs from the original answer"
        );
    }

    #[tokio::test]
    async fn active_and_global_listings_stay_off_disk() {
        let (mut r, root) = disk_rig();
        r.instances().await;
        r.cache
            .studies(&StudyQuery::all(100))
            .await
            .expect("studies");
        r.cache
            .patients(&PatientQuery { limit: 100 })
            .await
            .expect("patients");
        assert_eq!(stored(root.path()).len(), 0);
        r.remount(root.path());
        r.instances().await;
        r.cache
            .studies(&StudyQuery::all(100))
            .await
            .expect("studies");
        assert_eq!(r.fake.calls(Op::Instances), 2);
        assert_eq!(r.fake.calls(Op::Studies), 2);
    }

    #[tokio::test]
    async fn a_changed_count_after_a_remount_makes_the_disk_listing_stale() {
        let (mut r, root) = disk_rig();
        r.series().await;
        let before = r.instances().await;
        r.wait(HOUR);
        r.instances().await;
        r.delete_one();
        r.remount(root.path());
        r.series().await;
        let after = r.instances().await;
        assert_eq!(r.fake.calls(Op::Instances), 3);
        assert_eq!(after.len() + 1, before.len());
    }

    #[tokio::test]
    async fn disk_content_expires_after_the_blob_ttl() {
        let (mut r, root) = disk_rig();
        let key = Archive::standard().keys().remove(0);
        r.fetch(&key).await;
        r.wait(Duration::from_secs(30 * 86_400 - 1));
        r.remount(root.path());
        r.fetch(&key).await;
        assert_eq!(r.fake.calls(Op::Fetch), 1);
        r.wait(SECOND);
        r.remount(root.path());
        r.fetch(&key).await;
        assert_eq!(r.fake.calls(Op::Fetch), 2);
    }

    #[tokio::test]
    async fn a_changed_instance_record_after_a_remount_drops_disk_content() {
        let (mut r, root) = disk_rig();
        let key = r.instances().await[0].key.clone();
        r.fetch(&key).await;
        let new = renumbered(&Archive::standard().content(&key).expect("content"));
        r.fake
            .update(|a| assert_eq!(a.insert(new.clone()).as_ref(), Ok(&key)));
        r.remount(root.path());
        r.instances().await;
        assert_eq!(r.fetch(&key).await, new);
        assert_eq!(r.fake.calls(Op::Fetch), 2);
    }

    #[tokio::test]
    async fn damaged_disk_content_is_fetched_again() {
        let (mut r, root) = disk_rig();
        let a = Archive::standard();
        let key = a.keys().remove(0);
        r.fetch(&key).await;
        for p in stored(root.path()) {
            let mut data = std::fs::read(&p).expect("read");
            *data.last_mut().expect("payload") ^= 1;
            std::fs::write(&p, data).expect("write");
        }
        r.remount(root.path());
        assert_eq!(r.fetch(&key).await, *a.content(&key).expect("content"));
        assert_eq!(r.fake.calls(Op::Fetch), 2);
    }

    /// A copy of the Part 10 file `file` as instance `instance` of series `series` of study
    /// `study`.
    fn moved(file: &[u8], study: &str, series: &str, instance: &str) -> Vec<u8> {
        let mut o = OpenFileOptions::new()
            .from_reader(&file[128..])
            .expect("fixture parses");
        for (tag, v) in [
            (tags::STUDY_INSTANCE_UID, study),
            (tags::SERIES_INSTANCE_UID, series),
            (tags::SOP_INSTANCE_UID, instance),
        ] {
            o.put(DataElement::new(tag, VR::UI, PrimitiveValue::from(v)));
        }
        o.update_meta(|m| instance.clone_into(&mut m.media_storage_sop_instance_uid));
        let mut out = Vec::new();
        o.write_all(&mut out).expect("writing to memory succeeds");
        out
    }

    impl Rig {
        /// Stores `file` on the server and tells the cache.
        async fn upload(&self, file: Vec<u8>) -> Item {
            let item = validate(io::Cursor::new(&file), 1 << 30).expect("valid file");
            self.fake
                .store(&mut file.as_slice(), &item)
                .await
                .expect("stored");
            self.cache.stored(&item).await;
            item
        }

        /// A file of a new instance in the series of the rig.
        async fn new_instance(&self) -> Vec<u8> {
            let key = self.instances().await[0].key.clone();
            let file = Archive::standard().content(&key).expect("content");
            moved(
                &file,
                self.study.as_str(),
                self.series.as_str(),
                "1.2.826.0.1.3680043.99.1",
            )
        }
    }

    #[tokio::test]
    async fn a_store_makes_every_listing_that_can_hold_it_stale() {
        let r = rig(Policy::default());
        let all = StudyQuery::all(100);
        let one = StudyQuery {
            uid: Some(r.study.clone()),
            ..StudyQuery::all(100)
        };
        let patients = PatientQuery { limit: 100 };
        let file = r.new_instance().await;
        let before = r.instances().await.len();
        r.series().await;
        r.studies_of_patient().await;
        r.cache.studies(&one).await.expect("studies");
        r.cache.studies(&all).await.expect("studies");
        r.cache.patients(&patients).await.expect("patients");

        let item = r.upload(file).await;

        let after = r.instances().await;
        r.series().await;
        r.studies_of_patient().await;
        r.cache.studies(&one).await.expect("studies");
        r.cache.studies(&all).await.expect("studies");
        r.cache.patients(&patients).await.expect("patients");
        assert_eq!(after.len(), before + 1);
        assert!(after.iter().any(|i| i.key == item.key));
        assert_eq!(r.fake.calls(Op::Instances), 2);
        assert_eq!(r.fake.calls(Op::Series), 2);
        assert_eq!(r.fake.calls(Op::Studies), 6);
        assert_eq!(r.fake.calls(Op::Patients), 2);
    }

    #[tokio::test]
    async fn a_new_study_makes_the_listing_of_its_patient_stale() {
        let r = rig(Policy::default());
        let file = r.new_instance().await;
        r.studies_of_patient().await;

        let study = "1.2.826.0.1.3680043.99.2";
        r.upload(moved(&file, study, "1.2.826.0.1.3680043.99.2.1", study))
            .await;

        r.studies_of_patient().await;
        assert_eq!(r.fake.calls(Op::Studies), 2);
    }

    #[tokio::test]
    async fn a_store_makes_a_quiet_scope_active() {
        let r = rig(Policy::default());
        let file = r.new_instance().await;
        r.series().await;
        r.wait(HOUR);
        r.series().await;

        r.upload(file).await;

        r.series().await;
        r.wait(MINUTE);
        r.series().await;
        assert_eq!(r.fake.calls(Op::Series), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_listing_in_flight_during_a_store_is_not_kept() {
        let r = rig(Policy::default());
        let file = r.new_instance().await;
        r.fake.set_latency(Op::Studies, SECOND);
        let cache = Arc::clone(&r.cache);
        let pending = tokio::spawn(async move { cache.studies(&StudyQuery::all(100)).await });
        while r.fake.calls(Op::Studies) == 0 {
            tokio::task::yield_now().await;
        }

        r.upload(file).await;

        pending.await.expect("joined").expect("studies");
        r.cache
            .studies(&StudyQuery::all(100))
            .await
            .expect("studies");
        assert_eq!(r.fake.calls(Op::Studies), 2);
    }

    #[tokio::test]
    async fn a_store_drops_kept_content_in_memory_and_on_disk() {
        let (r, _root) = disk_rig();
        let key = r.instances().await[0].key.clone();
        let old = r.fetch(&key).await;
        let new = renumbered(&old);

        let item = r.upload(new.clone()).await;

        assert_eq!(item.key, key);
        assert_eq!(r.fetch(&key).await, new);
        assert_eq!(r.fake.calls(Op::Fetch), 2);
    }

    #[tokio::test]
    async fn prefetched_content_is_held_for_the_next_read() {
        let r = rig(Policy::default());
        let a = Archive::standard();
        let key = a.keys().remove(0);
        assert!(r.cache.prefetch(&key).await.expect("prefetch"));
        assert!(r.cache.prefetch(&key).await.expect("prefetch"));
        let held = r.cache.blob(&key).await.expect("blob");
        assert_eq!(*held, *a.content(&key).expect("content"));
        assert_eq!(r.fake.calls(Op::Fetch), 1);
    }

    #[tokio::test]
    async fn prefetch_stops_at_the_item_limit_and_keeps_nothing() {
        let a = Archive::standard();
        let key = a.keys().remove(0);
        let size = a.content(&key).expect("content").len() as u64;
        let r = rig(Policy {
            memory_max_item: OVERHEAD + size - 1,
            ..Policy::default()
        });
        assert!(!r.cache.prefetch(&key).await.expect("prefetch"));
        assert_eq!(r.fetch(&key).await, *a.content(&key).expect("content"));
        assert_eq!(r.fake.calls(Op::Fetch), 2);
    }

    #[tokio::test]
    async fn prefetch_errors_are_reported_and_not_kept() {
        let r = rig(Policy::default());
        let key = Archive::standard().keys().remove(0);
        r.fake
            .set_failure(Op::Fetch, Some(|| BackendError::Unavailable("down".into())));
        assert!(r.cache.prefetch(&key).await.is_err());
        r.fake.set_failure(Op::Fetch, None);
        r.fetch(&key).await;
        assert_eq!(r.fake.calls(Op::Fetch), 2);
    }
}
