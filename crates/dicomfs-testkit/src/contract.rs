//! Behavior that every [`Backend`] must show for the content of an [`Archive`].
//!
//! The suite panics on the first violation. Records are compared after sorting by UID,
//! because servers return them in any order.

use dicomfs_core::{
    Backend, BackendError, DateRange, InstanceKey, Patient, PatientKey, PatientQuery, StudyQuery,
    Uid,
};
use jiff::civil::date;

use crate::Archive;

const ALL: usize = 10_000;

/// Runs the whole suite. The archive must be the standard fixture.
pub async fn run(b: &dyn Backend, a: &Archive) {
    patients(b, a).await;
    studies(b, a).await;
    hierarchy(b, a).await;
    fetch(b, a).await;
}

async fn patients(b: &dyn Backend, a: &Archive) {
    let all = b
        .patients(&PatientQuery { limit: ALL })
        .await
        .expect("patients");
    assert!(!all.truncated, "a listing under the limit is complete");
    assert_eq!(all.items, Patient::from_studies(&a.studies()));
    let issuers: Vec<_> = all.items.iter().filter(|p| p.key.id == "P001").collect();
    assert_eq!(
        issuers.len(),
        2,
        "one PatientID under two issuers gives two patients"
    );

    let one = b
        .patients(&PatientQuery { limit: 1 })
        .await
        .expect("patients");
    assert!(
        one.truncated,
        "a listing cut at the limit is marked truncated"
    );
    assert!(one.items.len() <= 1);
}

async fn studies(b: &dyn Backend, a: &Archive) {
    let query = |patient, dates, limit| StudyQuery {
        patient,
        dates,
        ..StudyQuery::all(limit)
    };
    let uids = |query: StudyQuery| async move {
        let listing = b.studies(&query).await.expect("studies");
        let mut ids: Vec<String> = listing.items.iter().map(|s| s.uid.to_string()).collect();
        ids.sort();
        (ids, listing.truncated)
    };

    let all = b.studies(&query(None, None, ALL)).await.expect("studies");
    assert!(!all.truncated);
    let mut items = all.items;
    items.sort_by(|x, y| x.uid.as_str().cmp(y.uid.as_str()));
    assert_eq!(items, a.studies());

    let p001 = PatientKey {
        id: "P001".into(),
        issuer: None,
    };
    assert_eq!(
        uids(query(Some(p001), None, ALL)).await,
        (fixture_uids(&[1, 2]), false)
    );
    let day = DateRange::day(date(2024, 3, 1));
    assert_eq!(
        uids(query(None, Some(day), ALL)).await,
        (fixture_uids(&[1]), false)
    );
    let range = DateRange {
        first: date(1960, 1, 1),
        last: date(2023, 12, 31),
    };
    assert_eq!(
        uids(query(None, Some(range), ALL)).await,
        (fixture_uids(&[3, 5]), false),
        "a partial date (study 4) matches no day range"
    );
    let (cut, truncated) = uids(query(None, None, 2)).await;
    assert_eq!((cut.len(), truncated), (2, true));
    let by_uid = |u: &str| StudyQuery {
        uid: Some(uid(u)),
        ..StudyQuery::all(1)
    };
    let five = fixture_uids(&[5]);
    assert_eq!(uids(by_uid(&five[0])).await, (five, false));
    assert_eq!(uids(by_uid("2.25.999")).await, (vec![], false));
}

async fn hierarchy(b: &dyn Backend, a: &Archive) {
    for s in a.studies() {
        let mut series = b.series(&s.uid).await.expect("series");
        series.sort_by(|x, y| x.uid.as_str().cmp(y.uid.as_str()));
        assert_eq!(series, a.series(&s.uid), "series of {}", s.uid);
        for se in &series {
            let mut inst = b.instances(&s.uid, &se.uid).await.expect("instances");
            inst.sort_by(|x, y| x.key.instance.as_str().cmp(y.key.instance.as_str()));
            assert_eq!(
                inst,
                a.instances(&s.uid, &se.uid),
                "instances of {}",
                se.uid
            );
        }
    }
    let unknown = uid("2.25.999");
    assert_eq!(
        b.series(&unknown)
            .await
            .expect("series of an unknown study"),
        []
    );
}

async fn fetch(b: &dyn Backend, a: &Archive) {
    for key in a.keys() {
        let mut out = Vec::new();
        let n = b.fetch(&key, &mut out).await.expect("fetch");
        let expected = a.content(&key).expect("archive content");
        assert_eq!(n, out.len() as u64, "reported size of {}", key.instance);
        assert!(out == *expected, "content of {} differs", key.instance);
    }
    let first = a.keys().into_iter().next().expect("fixture has instances");
    let missing = InstanceKey {
        instance: uid("2.25.999.1.1"),
        ..first
    };
    let r = b.fetch(&missing, &mut Vec::new()).await;
    assert!(
        matches!(r, Err(BackendError::NotFound)),
        "fetch of a missing instance: {r:?}"
    );
}

fn fixture_uids(ns: &[u32]) -> Vec<String> {
    let mut u: Vec<String> = ns.iter().map(|&n| crate::fixture::study_uid(n)).collect();
    u.sort();
    u
}

fn uid(s: &str) -> Uid {
    Uid::parse(s).expect("valid UID")
}
