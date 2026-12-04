//! Mapping from DICOM attribute sets (query results, instance headers) to domain records.
//!
//! Both protocols deliver attributes as data sets: DICOMweb through DICOM JSON, DIMSE through
//! C-FIND responses. The tag lists are the attributes each level requests.

use std::str::FromStr;

use dicom_core::Tag;
use dicom_dictionary_std::tags;
use dicom_object::InMemDicomObject;

use crate::domain::{Instance, InstanceKey, Moment, PatientKey, Series, Study, Uid, UidError};

/// Attributes requested for a study record.
pub const STUDY: &[Tag] = &[
    tags::STUDY_INSTANCE_UID,
    tags::PATIENT_ID,
    tags::ISSUER_OF_PATIENT_ID,
    tags::PATIENT_NAME,
    tags::PATIENT_BIRTH_DATE,
    tags::STUDY_DATE,
    tags::STUDY_TIME,
    tags::TIMEZONE_OFFSET_FROM_UTC,
    tags::STUDY_DESCRIPTION,
    tags::ACCESSION_NUMBER,
    tags::MODALITIES_IN_STUDY,
    tags::NUMBER_OF_STUDY_RELATED_SERIES,
    tags::NUMBER_OF_STUDY_RELATED_INSTANCES,
];

/// Attributes requested for a series record.
pub const SERIES: &[Tag] = &[
    tags::STUDY_INSTANCE_UID,
    tags::SERIES_INSTANCE_UID,
    tags::MODALITY,
    tags::SERIES_NUMBER,
    tags::SERIES_DESCRIPTION,
    tags::SERIES_DATE,
    tags::SERIES_TIME,
    tags::NUMBER_OF_SERIES_RELATED_INSTANCES,
];

/// Attributes requested for an instance record.
pub const INSTANCE: &[Tag] = &[
    tags::STUDY_INSTANCE_UID,
    tags::SERIES_INSTANCE_UID,
    tags::SOP_INSTANCE_UID,
    tags::SOP_CLASS_UID,
    tags::INSTANCE_NUMBER,
    tags::ACQUISITION_DATE_TIME,
    tags::ACQUISITION_DATE,
    tags::ACQUISITION_TIME,
    tags::CONTENT_DATE,
    tags::CONTENT_TIME,
    tags::INSTANCE_CREATION_DATE,
    tags::INSTANCE_CREATION_TIME,
];

/// A required UID attribute is missing or invalid, so the record is unusable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("attribute {tag}: {error}")]
pub struct RecordError {
    pub tag: Tag,
    pub error: UidError,
}

pub fn study(o: &InMemDicomObject) -> Result<Study, RecordError> {
    Ok(Study {
        uid: uid(o, tags::STUDY_INSTANCE_UID)?,
        patient: PatientKey {
            id: text(o, tags::PATIENT_ID).unwrap_or_default(),
            issuer: text(o, tags::ISSUER_OF_PATIENT_ID),
        },
        patient_name: name(o, tags::PATIENT_NAME),
        patient_birth_date: text(o, tags::PATIENT_BIRTH_DATE),
        at: moment(o, tags::STUDY_DATE, tags::STUDY_TIME),
        tz: text(o, tags::TIMEZONE_OFFSET_FROM_UTC),
        description: text(o, tags::STUDY_DESCRIPTION),
        accession: text(o, tags::ACCESSION_NUMBER),
        modalities: texts(o, tags::MODALITIES_IN_STUDY),
        series_count: number(o, tags::NUMBER_OF_STUDY_RELATED_SERIES),
        instance_count: number(o, tags::NUMBER_OF_STUDY_RELATED_INSTANCES),
    })
}

pub fn series(o: &InMemDicomObject) -> Result<Series, RecordError> {
    Ok(Series {
        uid: uid(o, tags::SERIES_INSTANCE_UID)?,
        study: uid(o, tags::STUDY_INSTANCE_UID)?,
        modality: text(o, tags::MODALITY),
        number: number(o, tags::SERIES_NUMBER),
        description: text(o, tags::SERIES_DESCRIPTION),
        at: moment(o, tags::SERIES_DATE, tags::SERIES_TIME),
        instance_count: number(o, tags::NUMBER_OF_SERIES_RELATED_INSTANCES),
    })
}

pub fn instance(o: &InMemDicomObject) -> Result<Instance, RecordError> {
    Ok(Instance {
        key: InstanceKey {
            study: uid(o, tags::STUDY_INSTANCE_UID)?,
            series: uid(o, tags::SERIES_INSTANCE_UID)?,
            instance: uid(o, tags::SOP_INSTANCE_UID)?,
        },
        sop_class: uid(o, tags::SOP_CLASS_UID).ok(),
        number: number(o, tags::INSTANCE_NUMBER),
        acquired: text(o, tags::ACQUISITION_DATE_TIME),
        acquisition: moment(o, tags::ACQUISITION_DATE, tags::ACQUISITION_TIME),
        content: moment(o, tags::CONTENT_DATE, tags::CONTENT_TIME),
        created: moment(
            o,
            tags::INSTANCE_CREATION_DATE,
            tags::INSTANCE_CREATION_TIME,
        ),
    })
}

pub(crate) fn uid(o: &InMemDicomObject, tag: Tag) -> Result<Uid, RecordError> {
    Uid::parse(&text(o, tag).unwrap_or_default()).map_err(|error| RecordError { tag, error })
}

fn text(o: &InMemDicomObject, tag: Tag) -> Option<String> {
    let v = o.get(tag)?.to_str().ok()?;
    let v = v.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    (!v.is_empty()).then(|| v.to_owned())
}

fn texts(o: &InMemDicomObject, tag: Tag) -> Vec<String> {
    let Some(v) = o.get(tag).and_then(|e| e.to_multi_str().ok()) else {
        return Vec::new();
    };
    v.iter()
        .flat_map(|s| s.split('\\'))
        .map(|s| s.trim_matches(|c: char| c == '\0' || c.is_whitespace()))
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn name(o: &InMemDicomObject, tag: Tag) -> Option<String> {
    let v = text(o, tag)?;
    let alphabetic = v.split('=').next().unwrap_or_default().trim_end();
    (!alphabetic.is_empty()).then(|| alphabetic.to_owned())
}

fn number<T: FromStr>(o: &InMemDicomObject, tag: Tag) -> Option<T> {
    text(o, tag)?.parse().ok()
}

fn moment(o: &InMemDicomObject, date: Tag, time: Tag) -> Moment {
    Moment {
        date: text(o, date),
        time: text(o, time),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom_core::{DataElement, PrimitiveValue, VR, dicom_value};

    fn obj(elements: &[(Tag, VR, &str)]) -> InMemDicomObject {
        InMemDicomObject::from_element_iter(
            elements
                .iter()
                .map(|&(t, vr, v)| DataElement::new(t, vr, PrimitiveValue::from(v))),
        )
    }

    #[test]
    fn maps_a_study() {
        let mut o = obj(&[
            (tags::STUDY_INSTANCE_UID, VR::UI, "1.2.3\0"),
            (tags::PATIENT_ID, VR::LO, "P1 "),
            (tags::PATIENT_NAME, VR::PN, "DOE^JOHN=ドウ^ジョン"),
            (tags::STUDY_DATE, VR::DA, "20240301"),
            (tags::NUMBER_OF_STUDY_RELATED_SERIES, VR::IS, " 3 "),
        ]);
        o.put(DataElement::new(
            tags::MODALITIES_IN_STUDY,
            VR::CS,
            dicom_value!(Strs, ["CT", "SR "]),
        ));
        let s = study(&o).expect("valid study");
        assert_eq!(s.uid.as_str(), "1.2.3");
        assert_eq!(
            s.patient,
            PatientKey {
                id: "P1".into(),
                issuer: None
            }
        );
        assert_eq!(s.patient_name.as_deref(), Some("DOE^JOHN"));
        assert_eq!(
            s.at,
            Moment {
                date: Some("20240301".into()),
                time: None
            }
        );
        assert_eq!(s.modalities, ["CT", "SR"]);
        assert_eq!(s.series_count, Some(3));
        assert_eq!(s.instance_count, None);
        assert_eq!(s.description, None);
    }

    #[test]
    fn splits_backslash_joined_values() {
        let o = obj(&[(tags::MODALITIES_IN_STUDY, VR::CS, "CT\\MR")]);
        assert_eq!(texts(&o, tags::MODALITIES_IN_STUDY), ["CT", "MR"]);
    }

    #[test]
    fn missing_or_invalid_uid_rejects_the_record() {
        let e = series(&obj(&[(tags::STUDY_INSTANCE_UID, VR::UI, "1.2")])).unwrap_err();
        assert_eq!(
            e,
            RecordError {
                tag: tags::SERIES_INSTANCE_UID,
                error: UidError::Empty
            }
        );
        let e = study(&obj(&[(tags::STUDY_INSTANCE_UID, VR::UI, "../../x")])).unwrap_err();
        assert_eq!(e.error, UidError::Character);
    }

    #[test]
    fn invalid_optional_values_become_absent() {
        let o = obj(&[
            (tags::STUDY_INSTANCE_UID, VR::UI, "1.2"),
            (tags::SERIES_INSTANCE_UID, VR::UI, "1.2.1"),
            (tags::SOP_INSTANCE_UID, VR::UI, "1.2.1.1"),
            (tags::SOP_CLASS_UID, VR::UI, "not-a-uid"),
            (tags::INSTANCE_NUMBER, VR::IS, "x"),
            (tags::PATIENT_NAME, VR::PN, "=IDEO"),
        ]);
        let i = instance(&o).expect("valid instance");
        assert_eq!(i.sop_class, None);
        assert_eq!(i.number, None);
        assert_eq!(name(&o, tags::PATIENT_NAME), None);
    }
}
