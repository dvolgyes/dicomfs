//! Test support for dicomfs: fixtures, an in-memory archive, a fake backend and clock, and
//! the backend contract suite.
//!
//! Helpers panic on broken invariants, because a panic is how a test reports failure.

#![allow(clippy::missing_panics_doc)]

mod archive;
mod clock;
pub mod contract;
mod fake;
pub mod fixture;
#[cfg(feature = "orthanc")]
pub mod orthanc;
#[cfg(feature = "orthanc")]
pub mod proxy;
#[cfg(feature = "orthanc")]
pub mod pynetdicom;

pub use archive::Archive;
pub use clock::FakeClock;
pub use fake::{FakeBackend, Op};

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dicomfs_core::{Backend, Moment, PatientKey, PatientQuery};

    use super::*;

    #[tokio::test]
    async fn fake_backend_meets_the_contract() {
        let a = Archive::standard();
        contract::run(&FakeBackend::new(a.clone()), &a, contract::Fidelity::Bytes).await;
    }

    #[test]
    fn archive_reads_back_the_fixture() {
        let a = Archive::standard();
        assert_eq!(a.keys().len(), 9);
        let s1 = &a.studies()[0];
        assert_eq!(s1.uid.as_str(), fixture::study_uid(1));
        assert_eq!(s1.modalities, ["CT", "SR"]);
        assert_eq!((s1.series_count, s1.instance_count), (Some(2), Some(4)));
        let s4 = a
            .studies()
            .into_iter()
            .find(|s| s.tz.is_some())
            .expect("study 4");
        assert_eq!(
            s4.patient,
            PatientKey {
                id: "P002".into(),
                issuer: Some("HOSP".into())
            }
        );
        assert_eq!(s4.patient_name.as_deref(), Some("O/BRIEN^PAT"));
        assert_eq!(
            s4.at,
            Moment {
                date: Some("2023".into()),
                time: None
            }
        );
        let jp = a
            .studies()
            .into_iter()
            .find(|s| s.patient.id == "P003")
            .expect("study 5");
        assert_eq!(jp.patient_name.as_deref(), Some("山田^太郎"));
    }

    #[test]
    fn patient_latest_is_the_newest_study() {
        let p = dicomfs_core::Patient::from_studies(&Archive::standard().studies());
        let doe = p.iter().find(|p| {
            p.key
                == PatientKey {
                    id: "P001".into(),
                    issuer: None,
                }
        });
        let latest = &doe.expect("P001").latest;
        assert_eq!(latest.date.as_deref(), Some("20240415"));
    }

    #[tokio::test(start_paused = true)]
    async fn latency_and_call_counts_are_observable() {
        let b = FakeBackend::new(Archive::standard());
        b.set_latency(Op::Patients, Duration::from_secs(5));
        let t = tokio::time::Instant::now();
        b.patients(&PatientQuery { limit: 10 })
            .await
            .expect("patients");
        assert!(t.elapsed() >= Duration::from_secs(5));
        assert_eq!((b.calls(Op::Patients), b.calls(Op::Studies)), (1, 0));
    }

    #[tokio::test]
    async fn failures_apply_to_one_operation_until_cleared() {
        let b = FakeBackend::new(Archive::standard());
        let q = PatientQuery { limit: 10 };
        b.set_failure(Op::Patients, Some(|| dicomfs_core::BackendError::Timeout));
        assert!(matches!(
            b.patients(&q).await,
            Err(dicomfs_core::BackendError::Timeout)
        ));
        let all = dicomfs_core::StudyQuery::all(10);
        assert_eq!(b.studies(&all).await.expect("studies").items.len(), 5);
        b.set_failure(Op::Patients, None);
        assert!(b.patients(&q).await.is_ok());
        assert_eq!(b.calls(Op::Patients), 2);
    }

    #[test]
    fn removal_updates_the_counts() {
        let mut a = Archive::standard();
        let k = a.keys()[0].clone();
        let before = a.studies()[0].instance_count.expect("count");
        assert!(a.remove(&k));
        assert!(!a.remove(&k));
        assert_eq!(a.content(&k), None);
        assert_eq!(a.studies()[0].instance_count, Some(before - 1));
    }

    #[tokio::test]
    async fn updates_change_later_answers() {
        let b = FakeBackend::new(Archive::default());
        let q = dicomfs_core::StudyQuery::all(10);
        assert_eq!(b.studies(&q).await.expect("studies").items.len(), 0);
        b.update(|a| *a = Archive::standard());
        assert_eq!(b.studies(&q).await.expect("studies").items.len(), 5);
    }
}
