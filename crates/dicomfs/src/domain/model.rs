use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::domain::Uid;

/// Identity of a patient: `PatientID` qualified by `IssuerOfPatientID`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PatientKey {
    pub id: String,
    pub issuer: Option<String>,
}

/// A date (DA) and a time (TM) value, as the server reported them.
///
/// The values are not parsed here, because servers send partial and legacy forms; the
/// consumer decides how to interpret them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Moment {
    pub date: Option<String>,
    pub time: Option<String>,
}

/// A patient, as derived from the studies or a patient-level query.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Patient {
    pub key: PatientKey,
    /// Alphabetic group of `PatientName`, in DICOM PN form (`FAMILY^GIVEN`).
    pub name: Option<String>,
    pub birth_date: Option<String>,
    /// `StudyDate` and `StudyTime` of the study that sorts last, when known.
    pub latest: Moment,
}

impl Patient {
    /// Groups studies by patient key, in key order.
    ///
    /// Name and birth date come from the first study that has them. `latest` is the
    /// (date, time) text pair that sorts last.
    pub fn from_studies(studies: &[Study]) -> Vec<Patient> {
        let mut by_key: BTreeMap<&PatientKey, Patient> = BTreeMap::new();
        for s in studies {
            let p = by_key.entry(&s.patient).or_insert_with(|| Patient {
                key: s.patient.clone(),
                name: None,
                birth_date: None,
                latest: Moment::default(),
            });
            p.name = p.name.take().or_else(|| s.patient_name.clone());
            p.birth_date = p.birth_date.take().or_else(|| s.patient_birth_date.clone());
            if (&s.at.date, &s.at.time) > (&p.latest.date, &p.latest.time) {
                p.latest = s.at.clone();
            }
        }
        by_key.into_values().collect()
    }
}

/// A study.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Study {
    pub uid: Uid,
    pub patient: PatientKey,
    pub patient_name: Option<String>,
    pub patient_birth_date: Option<String>,
    /// `StudyDate` and `StudyTime`.
    pub at: Moment,
    /// `TimezoneOffsetFromUTC`, for example `+0100`.
    pub tz: Option<String>,
    pub description: Option<String>,
    pub accession: Option<String>,
    /// `ModalitiesInStudy`.
    pub modalities: Vec<String>,
    pub series_count: Option<u32>,
    pub instance_count: Option<u32>,
}

/// A series.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Series {
    pub uid: Uid,
    pub study: Uid,
    pub modality: Option<String>,
    pub number: Option<i32>,
    pub description: Option<String>,
    /// `SeriesDate` and `SeriesTime`.
    pub at: Moment,
    pub instance_count: Option<u32>,
}

/// Location of an instance in the study and series hierarchy.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct InstanceKey {
    pub study: Uid,
    pub series: Uid,
    pub instance: Uid,
}

/// A composite instance (one stored file).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Instance {
    pub key: InstanceKey,
    pub sop_class: Option<Uid>,
    pub number: Option<i32>,
    /// `AcquisitionDateTime` (DT).
    pub acquired: Option<String>,
    /// `AcquisitionDate` and `AcquisitionTime`.
    pub acquisition: Moment,
    /// `ContentDate` and `ContentTime`.
    pub content: Moment,
    /// `InstanceCreationDate` and `InstanceCreationTime`.
    pub created: Moment,
}

/// Result of a listing query that can stop at a limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listing<T> {
    pub items: Vec<T>,
    /// True when the server may hold more matches than `items`.
    pub truncated: bool,
}

impl<T> Listing<T> {
    pub fn complete(items: Vec<T>) -> Self {
        Self {
            items,
            truncated: false,
        }
    }
}
