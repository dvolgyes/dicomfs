//! Activity records: when each scope last changed, and what its listings last showed.

use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    time::{Duration, SystemTime},
};

use crate::domain::{InstanceKey, PatientKey, Uid};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cache::store::Key;

/// A part of the archive whose listings share one activity record.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Scope {
    Patient(PatientKey),
    Study(Uid),
    Series(Uid, Uid),
}

/// How long an answer stays valid.
#[derive(Debug)]
pub(crate) enum Class {
    Global,
    Scoped(Scope),
    Lasting,
}

impl Key {
    /// The scope whose children this answer lists, if any. A study query with patterns lists
    /// no scope.
    pub(crate) fn children(&self) -> Option<Scope> {
        match self {
            Key::Studies(q) if !q.patterns.is_empty() => None,
            Key::Studies(q) => match (&q.uid, &q.patient, &q.dates) {
                (None, Some(p), None) => Some(Scope::Patient(p.clone())),
                _ => None,
            },
            Key::Series(study) => Some(Scope::Study(study.clone())),
            Key::Instances(study, series) => Some(Scope::Series(study.clone(), series.clone())),
            Key::Patients(_) | Key::Content(_) => None,
        }
    }

    /// How long this answer stays valid. A study query with patterns is global.
    pub(crate) fn class(&self) -> Class {
        match self {
            Key::Studies(q) if !q.patterns.is_empty() => Class::Global,
            Key::Studies(q) => match (&q.uid, &q.patient, &q.dates) {
                (Some(uid), _, _) => Class::Scoped(Scope::Study(uid.clone())),
                (None, Some(p), None) => Class::Scoped(Scope::Patient(p.clone())),
                _ => Class::Global,
            },
            Key::Patients(_) => Class::Global,
            Key::Series(study) => Class::Scoped(Scope::Study(study.clone())),
            Key::Instances(study, series) => {
                Class::Scoped(Scope::Series(study.clone(), series.clone()))
            }
            Key::Content(_) => Class::Lasting,
        }
    }
}

/// Child counts a listing reports for a scope: series and instances.
pub(crate) type Counts = (Option<u32>, Option<u32>);

#[derive(Debug, Default)]
struct Record {
    /// Last activity; `None` until the scope is first listed.
    since: Option<SystemTime>,
    /// Number of changes seen, here or below.
    version: u64,
    print: Option<u64>,
    counts: Option<Counts>,
}

/// What a listing of a scope's children showed, and since when, kept with a stored listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Snapshot {
    since: SystemTime,
    print: u64,
    counts: Option<Counts>,
}

#[derive(Debug, Default)]
pub(crate) struct Activity {
    scopes: HashMap<Scope, Record>,
    owners: HashMap<Uid, PatientKey>,
    /// Number of stores through this cache; global listings are valid only within one.
    epoch: u64,
}

/// A fingerprint of a record or listing. SHA-256 makes it stable across runs of one build, so
/// stored fingerprints stay comparable after a remount. Another build can hash differently;
/// the scope then counts as changed once, which only shortens validity.
pub(crate) fn print(v: &impl Hash) -> u64 {
    let mut h = Stable(Sha256::new());
    v.hash(&mut h);
    h.finish()
}

struct Stable(Sha256);

impl Hasher for Stable {
    fn write(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    fn finish(&self) -> u64 {
        let d = self.0.clone().finalize();
        let mut first = [0; 8];
        first.copy_from_slice(&d[..8]);
        u64::from_le_bytes(first)
    }
}

impl Activity {
    /// Whether `scope` has seen no activity for `window` at `now`. A scope never listed, or
    /// with activity after `now` (the clock went back), is active.
    pub(crate) fn quiet(&self, scope: &Scope, window: Duration, now: SystemTime) -> bool {
        self.scopes
            .get(scope)
            .and_then(|r| r.since)
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|idle| idle >= window)
    }

    pub(crate) fn version(&self, scope: &Scope) -> u64 {
        self.scopes.get(scope).map_or(0, |r| r.version)
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Records a store of `key` for `patient`: its series, study and patient change, and the
    /// epoch advances.
    pub(crate) fn stored(&mut self, key: &InstanceKey, patient: &PatientKey, now: SystemTime) {
        self.owner(&key.study, patient);
        self.changed(Scope::Series(key.study.clone(), key.series.clone()), now);
        self.epoch += 1;
    }

    /// Records that a study belongs to a patient, so its activity reaches the patient.
    pub(crate) fn owner(&mut self, study: &Uid, patient: &PatientKey) {
        if self.owners.get(study) != Some(patient) {
            self.owners.insert(study.clone(), patient.clone());
        }
    }

    /// Records a listing of the children of `scope`, with fingerprint `print`.
    pub(crate) fn listed(&mut self, scope: &Scope, print: u64, now: SystemTime) {
        let r = self.scopes.entry(scope.clone()).or_default();
        let old = r.print.replace(print);
        r.since.get_or_insert(now);
        if old.is_some_and(|o| o != print) {
            self.changed(scope.clone(), now);
        }
    }

    /// Records the counts a parent listing reports for `scope`.
    pub(crate) fn counted(&mut self, scope: &Scope, counts: Counts, now: SystemTime) {
        let r = self.scopes.entry(scope.clone()).or_default();
        if r.counts.replace(counts).is_some_and(|o| o != counts) {
            self.changed(scope.clone(), now);
        }
    }

    /// The record of a scope that has been listed.
    pub(crate) fn snapshot(&self, scope: &Scope) -> Option<Snapshot> {
        let r = self.scopes.get(scope)?;
        Some(Snapshot {
            since: r.since?,
            print: r.print?,
            counts: r.counts,
        })
    }

    /// Takes over a snapshot stored by an earlier run, and returns whether the listing stored
    /// with it still agrees with what this run has seen.
    ///
    /// A scope already listed in this run keeps its record. Counts a parent listing of this
    /// run reports that differ from the snapshot's are a change.
    pub(crate) fn recall(&mut self, scope: &Scope, s: &Snapshot, now: SystemTime) -> bool {
        let r = self.scopes.entry(scope.clone()).or_default();
        if r.since.is_some() {
            return r.since == Some(s.since) && r.print == Some(s.print);
        }
        r.since = Some(s.since);
        r.print = Some(s.print);
        match (r.counts, s.counts) {
            (Some(now_counts), Some(then)) if now_counts != then => {
                self.changed(scope.clone(), now);
                false
            }
            (None, then) => {
                r.counts = then;
                true
            }
            _ => true,
        }
    }

    /// Marks activity in `scope` and every enclosing scope.
    fn changed(&mut self, scope: Scope, now: SystemTime) {
        let mut next = Some(scope);
        while let Some(s) = next {
            let r = self.scopes.entry(s.clone()).or_default();
            r.since = Some(now);
            r.version += 1;
            next = match s {
                Scope::Series(study, _) => Some(Scope::Study(study)),
                Scope::Study(uid) => self.owners.get(&uid).cloned().map(Scope::Patient),
                Scope::Patient(_) => None,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: SystemTime = SystemTime::UNIX_EPOCH;
    const HOUR: Duration = Duration::from_hours(1);

    fn uid(s: &str) -> Uid {
        Uid::parse(s).expect("UID")
    }

    fn patient() -> PatientKey {
        PatientKey {
            id: "P".into(),
            issuer: None,
        }
    }

    #[test]
    fn a_scope_is_quiet_from_one_window_after_its_first_listing() {
        let mut a = Activity::default();
        let s = Scope::Study(uid("1.2"));
        assert!(!a.quiet(&s, HOUR, T0 + HOUR * 2), "never listed");
        a.listed(&s, 1, T0);
        a.listed(&s, 1, T0 + HOUR / 2);
        assert!(!a.quiet(&s, HOUR, T0 + HOUR - Duration::from_secs(1)));
        assert!(a.quiet(&s, HOUR, T0 + HOUR));
        assert!(!a.quiet(&s, HOUR, T0 - Duration::from_secs(1)));
    }

    #[test]
    fn a_change_reaches_the_study_and_the_patient() {
        let mut a = Activity::default();
        let (st, se) = (uid("1.2"), uid("1.2.3"));
        let scopes = [
            Scope::Series(st.clone(), se.clone()),
            Scope::Study(st.clone()),
            Scope::Patient(patient()),
        ];
        a.owner(&st, &patient());
        for s in &scopes {
            a.listed(s, 1, T0);
        }
        a.listed(&scopes[0], 2, T0 + HOUR * 2);
        for s in &scopes {
            assert_eq!(a.version(s), 1, "{s:?}");
            assert!(!a.quiet(s, HOUR, T0 + HOUR * 2), "{s:?}");
        }
    }

    #[test]
    fn a_recalled_snapshot_keeps_its_quiet_time_unless_this_run_knows_better() {
        let s = Scope::Study(uid("1.2"));
        let mut earlier = Activity::default();
        earlier.counted(&s, (Some(1), Some(4)), T0);
        earlier.listed(&s, 7, T0);
        let snap = earlier.snapshot(&s).expect("listed");

        let mut a = Activity::default();
        assert!(a.recall(&s, &snap, T0 + HOUR * 3));
        assert!(a.quiet(&s, HOUR, T0 + HOUR));
        a.listed(&s, 7, T0 + HOUR * 3);
        assert_eq!(a.version(&s), 0, "the same listing is no change");

        let mut listed = Activity::default();
        listed.listed(&s, 7, T0 + HOUR);
        assert!(!listed.recall(&s, &snap, T0 + HOUR * 3));
        assert!(!listed.quiet(&s, HOUR, T0 + HOUR));

        let mut recounted = Activity::default();
        recounted.counted(&s, (Some(1), Some(5)), T0 + HOUR * 3);
        assert!(!recounted.recall(&s, &snap, T0 + HOUR * 3));
        assert_eq!(recounted.version(&s), 1);
        assert!(!recounted.quiet(&s, HOUR, T0 + HOUR * 3));
    }

    #[test]
    fn changed_counts_are_a_change_and_first_counts_are_not() {
        let mut a = Activity::default();
        let s = Scope::Study(uid("1.2"));
        a.counted(&s, (Some(1), Some(4)), T0);
        a.counted(&s, (Some(1), Some(4)), T0);
        assert_eq!(a.version(&s), 0);
        assert!(!a.quiet(&s, HOUR, T0 + HOUR), "counts alone are no listing");
        a.counted(&s, (Some(1), Some(5)), T0);
        assert_eq!(a.version(&s), 1);
    }

    #[test]
    fn a_patterned_study_query_is_global_even_for_one_patient() {
        let mine = crate::domain::StudyQuery {
            patient: Some(patient()),
            ..crate::domain::StudyQuery::all(10)
        };
        assert!(matches!(
            Key::Studies(mine.clone()).class(),
            Class::Scoped(_)
        ));
        let mut patterned = mine;
        patterned
            .patterns
            .insert(crate::domain::Field::Modality, "CT".into());
        let key = Key::Studies(patterned);
        assert!(matches!(key.class(), Class::Global));
        assert_eq!(key.children(), None);
    }
}
