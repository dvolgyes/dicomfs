//! Behavior that every [`Backend`] must show for the content of an [`Archive`].
//!
//! The suite panics on the first violation. Records are compared after sorting by UID,
//! because servers return them in any order.

use std::io::Cursor;

use crate::domain::{
    Backend, BackendError, DateRange, Field, InstanceKey, Patient, PatientKey, PatientQuery,
    StudyQuery, Uid, identify,
};
use jiff::civil::date;

use crate::testkit::Archive;

const ALL: usize = 10_000;

/// How exactly a backend returns stored files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fidelity {
    /// The stored file, byte for byte.
    Bytes,
    /// The stored data set in the stored transfer syntax, with a file meta group of the
    /// backend's own.
    DataSet,
}

/// Runs the whole suite. The archive must be the standard fixture.
pub async fn run(b: &dyn Backend, a: &Archive, fidelity: Fidelity) {
    patients(b, a).await;
    studies(b, a).await;
    patterns(b).await;
    hierarchy(b, a).await;
    fetch(b, a, fidelity).await;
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

type Conditions = &'static [(Field, &'static str)];

/// Patterns in the forms that every server matches alike: exact case, `*` and `?`.
async fn patterns(b: &dyn Backend) {
    let select = async |conditions: &[(Field, &str)], dates| {
        let mut q = StudyQuery {
            dates,
            ..StudyQuery::all(ALL)
        };
        for (f, p) in conditions {
            q.patterns.insert(*f, (*p).to_owned());
        }
        let mut ids: Vec<String> = b
            .studies(&q)
            .await
            .expect("studies")
            .items
            .iter()
            .map(|s| s.uid.to_string())
            .collect();
        ids.sort();
        ids
    };
    let cases: [(Conditions, &[u32]); 7] = [
        (&[(Field::Modality, "CT")], &[1, 3]),
        (&[(Field::Modality, "SR")], &[1]),
        (&[(Field::PatientName, "DOE^J*")], &[1, 2, 3]),
        (&[(Field::PatientName, "DOE^JO?N")], &[1, 2]),
        (&[(Field::PatientId, "P00*")], &[1, 2, 3, 4, 5]),
        (&[(Field::AccessionNumber, "ACC2")], &[2]),
        (
            &[(Field::StudyDescription, "*CT"), (Field::PatientId, "P001")],
            &[1, 3],
        ),
    ];
    for (conditions, expected) in cases {
        assert_eq!(
            select(conditions, None).await,
            fixture_uids(expected),
            "{conditions:?}"
        );
    }
    let year = DateRange {
        first: date(2024, 1, 1),
        last: date(2024, 12, 31),
    };
    assert_eq!(
        select(&[(Field::Modality, "CT")], Some(year)).await,
        fixture_uids(&[1])
    );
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

async fn fetch(b: &dyn Backend, a: &Archive, fidelity: Fidelity) {
    for key in a.keys() {
        let mut out = Vec::new();
        let n = b.fetch(&key, &mut out).await.expect("fetch");
        let expected = a.content(&key).expect("archive content");
        assert_eq!(n, out.len() as u64, "reported size of {}", key.instance);
        match fidelity {
            Fidelity::Bytes => assert!(out == *expected, "content of {} differs", key.instance),
            Fidelity::DataSet => assert!(
                same_data_set(&out, &expected),
                "data set of {} differs",
                key.instance
            ),
        }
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

/// Whether two Part 10 files hold byte-identical data sets in the same transfer syntax for the
/// same instance. The file meta groups can differ, because DIMSE does not carry them.
pub fn same_data_set(a: &[u8], b: &[u8]) -> bool {
    fn data(f: &[u8]) -> Option<(Uid, InstanceKey, &[u8])> {
        let item = identify(Cursor::new(f), u64::MAX).ok()?;
        let at = usize::try_from(item.data_offset).ok()?;
        Some((item.syntax, item.key, f.get(at..)?))
    }
    matches!((data(a), data(b)), (Some(x), Some(y)) if x == y)
}

fn fixture_uids(ns: &[u32]) -> Vec<String> {
    let mut u: Vec<String> = ns
        .iter()
        .map(|&n| crate::testkit::fixture::study_uid(n))
        .collect();
    u.sort();
    u
}

fn uid(s: &str) -> Uid {
    Uid::parse(s).expect("valid UID")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rewritten(file: &[u8], f: impl FnOnce(&mut dicom_object::FileMetaTable)) -> Vec<u8> {
        let mut o = dicom_object::OpenFileOptions::new()
            .from_reader(&file[128..])
            .expect("fixture file");
        o.update_meta(f);
        let mut out = Vec::new();
        o.write_all(&mut out).expect("write");
        out
    }

    #[test]
    fn data_set_comparison_ignores_only_other_meta_attributes() {
        let a = Archive::standard();
        let keys = a.keys();
        let x = a.content(&keys[0]).expect("content");
        let y = a.content(&keys[1]).expect("content");
        assert!(same_data_set(&x, &x));
        assert!(!same_data_set(&x, &y));
        assert!(!same_data_set(&x, b"not a file"));
        let other_implementation = rewritten(&x, |m| {
            m.implementation_class_uid = "2.25.1".into();
            m.implementation_version_name = Some("OTHER".into());
        });
        assert!(other_implementation[..] != x[..]);
        assert!(same_data_set(&x, &other_implementation));
        let other_syntax = rewritten(&x, |m| m.transfer_syntax = "1.2.840.10008.1.2\0".into());
        assert!(!same_data_set(&x, &other_syntax));
    }

    #[test]
    fn data_set_comparison_compares_bytes() {
        let a = Archive::standard();
        let x = a.content(&a.keys()[0]).expect("content");
        let number = [0x20, 0x00, 0x13, 0x00, b'I', b'S', 2, 0, b'1', b' '];
        let at = x
            .windows(number.len())
            .position(|w| w == number)
            .expect("instance number 1");
        let mut padded = x.to_vec();
        padded[at + number.len() - 1] = 0;
        assert!(!same_data_set(&x, &padded), "a changed padding byte");
    }
}
