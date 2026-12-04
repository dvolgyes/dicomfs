//! Byte-bounded memory store with least-recently-used eviction and per-key turns.

use std::{
    collections::{BTreeMap, HashMap},
    mem::size_of,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::SystemTime,
};

use crate::domain::{
    Blob, Instance, InstanceKey, Listing, Patient, PatientQuery, Series, Study, StudyQuery, Uid,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as Gate, OwnedMutexGuard};

/// Identity of a backend answer.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum Key {
    Patients(PatientQuery),
    Studies(StudyQuery),
    Series(Uid),
    Instances(Uid, Uid),
    Content(InstanceKey),
}

/// A backend answer.
#[derive(Debug, Clone)]
pub(crate) enum Value {
    Patients(Arc<Listing<Patient>>),
    Studies(Arc<Listing<Study>>),
    Series(Arc<Vec<Series>>),
    Instances(Arc<Vec<Instance>>),
    Content(Blob),
}

pub(crate) const OVERHEAD: u64 = 128;

impl Value {
    /// The bytes that represent this answer on disk, if it can be represented.
    pub(crate) fn encode(&self) -> Option<Vec<u8>> {
        let json = match self {
            Value::Patients(l) => serde_json::to_vec(&**l),
            Value::Studies(l) => serde_json::to_vec(&**l),
            Value::Series(l) => serde_json::to_vec(&**l),
            Value::Instances(l) => serde_json::to_vec(&**l),
            Value::Content(c) => return Some(c.to_vec()),
        };
        json.ok()
    }

    /// The answer to `key` that `bytes` represent, or `None` if they represent none.
    pub(crate) fn decode(key: &Key, bytes: Vec<u8>) -> Option<Value> {
        let v = match key {
            Key::Patients(_) => Value::Patients(Arc::new(serde_json::from_slice(&bytes).ok()?)),
            Key::Studies(_) => Value::Studies(Arc::new(serde_json::from_slice(&bytes).ok()?)),
            Key::Series(_) => Value::Series(Arc::new(serde_json::from_slice(&bytes).ok()?)),
            Key::Instances(..) => Value::Instances(Arc::new(serde_json::from_slice(&bytes).ok()?)),
            Key::Content(_) => Value::Content(Arc::new(bytes)),
        };
        Some(v)
    }

    /// Approximate memory use in bytes. Listings count their records, not the text they own.
    fn weight(&self) -> u64 {
        let records = |n: usize, each: usize| (n * each) as u64;
        OVERHEAD
            + match self {
                Value::Patients(l) => records(l.items.len(), size_of::<Patient>()),
                Value::Studies(l) => records(l.items.len(), size_of::<Study>()),
                Value::Series(l) => records(l.len(), size_of::<Series>()),
                Value::Instances(l) => records(l.len(), size_of::<Instance>()),
                Value::Content(c) => c.len() as u64,
            }
    }
}

/// A stored answer: its value, when the backend completed it, and its version: for a
/// listing, the version of its scope at that time; for content, the fingerprint of the
/// instance record it was fetched under, or 0 when unknown.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    pub(crate) value: Value,
    pub(crate) at: SystemTime,
    pub(crate) version: u64,
}

#[derive(Debug)]
pub(crate) struct Store {
    inner: Mutex<Inner>,
    max: u64,
    max_item: u64,
}

#[derive(Debug, Default)]
struct Inner {
    entries: HashMap<Key, (Entry, u64)>,
    order: BTreeMap<u64, Key>,
    tick: u64,
    bytes: u64,
    gates: HashMap<Key, Arc<Gate<()>>>,
}

/// Exclusive right to load one key. Requests for the same key wait for each other.
#[derive(Debug)]
pub(crate) struct Turn<'a> {
    store: &'a Store,
    key: Key,
    guard: Option<OwnedMutexGuard<()>>,
}

impl Store {
    /// A store of at most `max` bytes that keeps no single entry above `max_item` bytes.
    pub(crate) fn new(max: u64, max_item: u64) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            max,
            max_item: max_item.min(max),
        }
    }

    /// Waits until no other request holds the turn of `key`.
    pub(crate) async fn turn(&self, key: &Key) -> Turn<'_> {
        let gate = Arc::clone(self.lock().gates.entry(key.clone()).or_default());
        Turn {
            store: self,
            key: key.clone(),
            guard: Some(gate.lock_owned().await),
        }
    }

    /// Size of the largest content that can be kept.
    pub(crate) fn room(&self) -> u64 {
        self.max_item.saturating_sub(OVERHEAD)
    }

    /// The entry of `key`, without marking it as used.
    pub(crate) fn peek(&self, key: &Key) -> Option<Entry> {
        self.lock().entries.get(key).map(|(e, _)| e.clone())
    }

    pub(crate) fn get(&self, key: &Key) -> Option<Entry> {
        let mut inner = self.lock();
        let Inner {
            entries,
            order,
            tick,
            ..
        } = &mut *inner;
        let (entry, used) = entries.get_mut(key)?;
        order.remove(used);
        *tick += 1;
        *used = *tick;
        order.insert(*tick, key.clone());
        Some(entry.clone())
    }

    /// Keeps `entry`, evicting the least recently used entries as needed. An entry above the
    /// item limit is not kept, and replaces nothing.
    pub(crate) fn put(&self, key: Key, entry: Entry) {
        let weight = entry.value.weight();
        if weight > self.max_item {
            return;
        }
        let mut inner = self.lock();
        inner.remove(&key);
        inner.tick += 1;
        let tick = inner.tick;
        inner.order.insert(tick, key.clone());
        inner.entries.insert(key, (entry, tick));
        inner.bytes += weight;
        while inner.bytes > self.max {
            let Some((_, k)) = inner.order.pop_first() else {
                break;
            };
            inner.remove(&k);
        }
    }

    pub(crate) fn remove(&self, key: &Key) {
        self.lock().remove(key);
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Inner {
    fn remove(&mut self, key: &Key) {
        if let Some((e, used)) = self.entries.remove(key) {
            self.order.remove(&used);
            self.bytes -= e.value.weight();
        }
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut inner = self.store.lock();
        if inner
            .gates
            .get(&self.key)
            .is_some_and(|g| Arc::strong_count(g) == 2)
        {
            inner.gates.remove(&self.key);
        }
        self.guard = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content(n: usize) -> Entry {
        Entry {
            value: Value::Content(Arc::new(vec![0; n])),
            at: SystemTime::UNIX_EPOCH,
            version: 0,
        }
    }

    fn key(n: u32) -> Key {
        Key::Series(Uid::parse(&format!("1.{n}")).expect("UID"))
    }

    #[test]
    fn the_least_recently_used_entry_goes_first() {
        let s = Store::new(3 * (OVERHEAD + 100), u64::MAX);
        for n in 0..3 {
            s.put(key(n), content(100));
        }
        s.get(&key(0));
        s.put(key(3), content(100));
        assert!(s.get(&key(0)).is_some());
        assert!(s.get(&key(1)).is_none());
        assert!(s.get(&key(2)).is_some());
        assert_eq!(s.lock().bytes, 3 * (OVERHEAD + 100));
    }

    #[test]
    fn oversized_entries_are_not_kept() {
        let s = Store::new(10_000, OVERHEAD + 100);
        s.put(key(0), content(100));
        s.put(key(1), content(101));
        assert!(s.get(&key(0)).is_some());
        assert!(s.get(&key(1)).is_none());
        assert_eq!(s.room(), 100);
    }

    #[test]
    fn replacing_an_entry_frees_its_bytes() {
        let s = Store::new(10_000, 10_000);
        s.put(key(0), content(100));
        s.put(key(0), content(50));
        assert_eq!(s.lock().bytes, OVERHEAD + 50);
        s.remove(&key(0));
        assert_eq!(s.lock().bytes, 0);
    }

    #[tokio::test]
    async fn turns_are_released_and_forgotten() {
        let s = Store::new(10, 10);
        drop(s.turn(&key(0)).await);
        drop(s.turn(&key(0)).await);
        assert_eq!(s.lock().gates.len(), 0);
    }
}
