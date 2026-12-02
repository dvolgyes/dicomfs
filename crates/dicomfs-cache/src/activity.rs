//! Activity records: when each scope last changed, and what its listings last showed.

use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    time::{Duration, SystemTime},
};

use dicomfs_core::{PatientKey, Uid};

use crate::store::Key;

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
    /// The scope whose children this answer lists, if any.
    pub(crate) fn children(&self) -> Option<Scope> {
        match self {
            Key::Studies(q) => match (&q.uid, &q.patient, &q.dates) {
                (None, Some(p), None) => Some(Scope::Patient(p.clone())),
                _ => None,
            },
            Key::Series(study) => Some(Scope::Study(study.clone())),
            Key::Instances(study, series) => Some(Scope::Series(study.clone(), series.clone())),
            Key::Patients(_) | Key::Content(_) => None,
        }
    }

    pub(crate) fn class(&self) -> Class {
        match self {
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

#[derive(Debug, Default)]
pub(crate) struct Activity {
    scopes: HashMap<Scope, Record>,
    owners: HashMap<Uid, PatientKey>,
}

/// A fingerprint of a record or listing, stable within one process.
pub(crate) fn print(v: &impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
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
}
