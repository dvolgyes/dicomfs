//! Associations that wait for their next operation.
//!
//! An association that ended its operation complete waits here for an operation that proposes
//! the same presentation contexts, for the keep time of the configuration (default [`KEEP`]).
//! The keep time is short on purpose: many servers serve few associations at a time, and a
//! waiting association holds one of them. Orthanc, for example, serves four, and an operation
//! on a fifth association waits up to a second while four others are idle. Back-to-back
//! operations, such as the files of one copy, come within a few milliseconds.
//!
//! An association that the server closed or spoke on while it waited is dropped when it is
//! taken. At most [`MAX_IDLE`] associations wait.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError, atomic::AtomicU64},
    time::Duration,
};

use crate::domain::Uid;

use crate::dimse::wire::Channel;

/// Default time that an association waits for its next operation.
pub const KEEP: Duration = Duration::from_millis(10);
/// Most waiting associations.
const MAX_IDLE: usize = 8;

/// The operation, and so the presentation contexts that an association proposes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Key {
    Find,
    /// A C-GET that receives this storage SOP class.
    Get(Uid),
    /// A C-STORE of this SOP class in this transfer syntax.
    Store(Uid, Uid),
}

type Waiting = HashMap<Key, Vec<(u64, Channel)>>;

pub(crate) struct Pool {
    keep: Duration,
    idle: Arc<Mutex<Waiting>>,
    next: AtomicU64,
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let n: usize = lock(&self.idle).values().map(Vec::len).sum();
        f.debug_struct("Pool")
            .field("keep", &self.keep)
            .field("idle", &n)
            .finish_non_exhaustive()
    }
}

impl Pool {
    pub(crate) fn new(keep: Duration) -> Self {
        Self {
            keep,
            idle: Arc::default(),
            next: AtomicU64::new(0),
        }
    }

    /// The association for `key` that waited the shortest time and is still usable.
    pub(crate) fn take(&self, key: &Key) -> Option<Channel> {
        let mut idle = lock(&self.idle);
        let waiting = idle.get_mut(key)?;
        while let Some((_, mut ch)) = waiting.pop() {
            if ch.usable() {
                return Some(ch);
            }
            tracing::debug!("the server ended a waiting association");
        }
        None
    }

    /// Keeps `ch` for the next operation with `key` for the keep time, or releases it at once
    /// when the keep time is zero or enough associations wait.
    pub(crate) fn put(&self, key: Key, ch: Channel) {
        let id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        {
            let mut idle = lock(&self.idle);
            if self.keep.is_zero() || idle.values().map(Vec::len).sum::<usize>() >= MAX_IDLE {
                drop(idle);
                tokio::spawn(ch.close(true));
                return;
            }
            idle.entry(key.clone()).or_default().push((id, ch));
        }
        let (idle, keep) = (Arc::downgrade(&self.idle), self.keep);
        tokio::spawn(async move {
            tokio::time::sleep(keep).await;
            let Some(idle) = idle.upgrade() else {
                return;
            };
            let ch = {
                let mut idle = lock(&idle);
                let waiting = idle.get_mut(&key);
                waiting.and_then(|w| {
                    let i = w.iter().position(|(n, _)| *n == id)?;
                    Some(w.remove(i).1)
                })
            };
            if let Some(ch) = ch {
                ch.close(true).await;
            }
        });
    }
}

fn lock(idle: &Mutex<Waiting>) -> MutexGuard<'_, Waiting> {
    idle.lock().unwrap_or_else(PoisonError::into_inner)
}
