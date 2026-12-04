//! C-FIND identifiers and the response loop.

use crate::domain::{BackendError, Field, StudyQuery, Uid, attributes::RecordError};
use dicom_core::{
    DataElement, PrimitiveValue, Tag, VR,
    dictionary::{DataDictionary, DataDictionaryEntry},
};
use dicom_dictionary_std::{StandardDataDictionary, tags};
use dicom_object::InMemDicomObject;
use jiff::civil::Date;

use crate::dimse::wire::{self, C_FIND_RQ, C_FIND_RSP, Channel, element};

/// Study Root Query/Retrieve Information Model - FIND.
pub(crate) const STUDY_ROOT: &str = "1.2.840.10008.5.1.4.1.2.2.1";

#[derive(Debug, Clone, Copy)]
pub(crate) enum Level {
    Study,
    Series,
    Image,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Level::Study => "STUDY",
            Level::Series => "SERIES",
            Level::Image => "IMAGE",
        }
    }
}

/// An identifier that asks for `keys` at `level`. Text values are UTF-8.
pub(crate) fn identifier(level: Level, keys: &[Tag]) -> InMemDicomObject {
    let mut o = InMemDicomObject::new_empty();
    o.put(element(tags::SPECIFIC_CHARACTER_SET, VR::CS, "ISO_IR 192"));
    o.put(element(tags::QUERY_RETRIEVE_LEVEL, VR::CS, level.name()));
    for &t in keys {
        o.put(DataElement::new(t, vr(t), PrimitiveValue::Empty));
    }
    o
}

/// Sets a matching key. Values are element values, never parsed by this client.
pub(crate) fn set(o: &mut InMemDicomObject, tag: Tag, value: &str) {
    o.put(element(tag, vr(tag), value));
}

fn vr(t: Tag) -> VR {
    StandardDataDictionary
        .by_tag(t)
        .map_or(VR::UN, |e| e.vr().relaxed())
}

/// The STUDY level identifier of `q`.
pub(crate) fn studies(q: &StudyQuery) -> InMemDicomObject {
    let mut o = identifier(Level::Study, crate::domain::attributes::STUDY);
    if let Some(uid) = &q.uid {
        set(&mut o, tags::STUDY_INSTANCE_UID, uid.as_str());
    }
    if let Some(p) = &q.patient {
        set(&mut o, tags::PATIENT_ID, &p.id);
        if let Some(issuer) = &p.issuer {
            set(&mut o, tags::ISSUER_OF_PATIENT_ID, issuer);
        }
    }
    if let Some(r) = q.dates {
        set(
            &mut o,
            tags::STUDY_DATE,
            &format!("{}-{}", da(r.first), da(r.last)),
        );
    }
    for (f, pattern) in &q.patterns {
        set(&mut o, field(*f), pattern);
    }
    o
}

fn field(f: Field) -> Tag {
    match f {
        Field::PatientName => tags::PATIENT_NAME,
        Field::PatientId => tags::PATIENT_ID,
        Field::AccessionNumber => tags::ACCESSION_NUMBER,
        Field::StudyDescription => tags::STUDY_DESCRIPTION,
        Field::Modality => tags::MODALITIES_IN_STUDY,
    }
}

fn da(d: Date) -> String {
    d.strftime("%Y%m%d").to_string()
}

/// Matches of one C-FIND.
#[derive(Debug)]
pub(crate) struct Found {
    pub(crate) objects: Vec<InMemDicomObject>,
    /// More than the wanted number of matches exist; the operation did not finish.
    pub(crate) cut: bool,
}

/// Sends a C-FIND and collects matches until the final response, or until more than
/// `wanted` matches arrived. The data sets together may hold at most `max_bytes`.
pub(crate) async fn run(
    ch: &mut Channel,
    identifier: &InMemDicomObject,
    wanted: usize,
    max_bytes: u64,
) -> Result<Found, BackendError> {
    let (pc, ts) = ch.context(STUDY_ROOT).ok_or_else(|| {
        BackendError::Unavailable("the server does not offer Study Root C-FIND".into())
    })?;
    let ts = wire::syntax(ts)?;
    let mut data = Vec::new();
    identifier
        .write_dataset_with_ts(&mut data, &ts)
        .map_err(|e| BackendError::Protocol(format!("cannot encode a query: {e}")))?;
    let command = wire::command(
        C_FIND_RQ,
        STUDY_ROOT,
        true,
        [
            element(tags::MESSAGE_ID, VR::US, ch.message_id()),
            element(tags::PRIORITY, VR::US, 0_u16),
        ],
    )?;
    ch.send(pc, command, Some(data)).await?;

    let (mut objects, mut bytes, mut skipped) = (Vec::new(), 0u64, 0usize);
    loop {
        let c = ch.command().await?;
        if c.field()? != C_FIND_RSP || c.pc != pc {
            return Err(BackendError::Protocol(
                "the server answered a C-FIND with another message".into(),
            ));
        }
        let status = c.status()?;
        if !wire::pending(status) {
            if skipped > 0 {
                tracing::warn!(
                    skipped,
                    "C-FIND matches that cannot be decoded were skipped"
                );
            }
            return match status {
                0x0000 => Ok(Found {
                    objects,
                    cut: false,
                }),
                s => Err(wire::failed("C-FIND", s)),
            };
        }
        if !c.has_data()? {
            return Err(BackendError::Protocol(
                "a pending C-FIND response has no identifier".into(),
            ));
        }
        let d = ch.data(pc, max_bytes - bytes).await?;
        bytes += d.len() as u64;
        match InMemDicomObject::read_dataset_with_ts(&d[..], &ts) {
            Ok(o) => objects.push(o),
            Err(_) => skipped += 1,
        }
        if objects.len() > wanted {
            return Ok(Found { objects, cut: true });
        }
    }
}

/// Converts objects to records, skipping those without valid UIDs.
pub(crate) fn convert<T>(
    objects: &[InMemDicomObject],
    f: fn(&InMemDicomObject) -> Result<T, RecordError>,
) -> Vec<T> {
    objects
        .iter()
        .filter_map(|o| {
            f(o).inspect_err(|e| tracing::warn!(error = %e, "skipped a C-FIND match"))
                .ok()
        })
        .collect()
}

/// Sets `tag` to `uid` when the server left it out.
pub(crate) fn fill(o: &mut InMemDicomObject, tag: Tag, uid: &Uid) {
    if o.get(tag)
        .is_none_or(|e| e.to_str().is_ok_and(|s| s.trim().is_empty()))
    {
        o.put(element(tag, VR::UI, uid.as_str()));
    }
}

#[cfg(test)]
mod tests {
    use crate::domain::{DateRange, PatientKey, attributes};
    use jiff::civil::date;

    use super::*;

    fn value(o: &InMemDicomObject, t: Tag) -> Option<String> {
        o.get(t).map(|e| e.to_str().expect("text").into_owned())
    }

    #[test]
    fn study_conditions_become_matching_keys() {
        let q = StudyQuery {
            uid: Some(Uid::parse("1.2.3").expect("UID")),
            patient: Some(PatientKey {
                id: "A*B".into(),
                issuer: Some("HOSP".into()),
            }),
            dates: Some(DateRange {
                first: date(2024, 3, 1),
                last: date(2024, 3, 31),
            }),
            patterns: [
                (Field::PatientName, "山田*".to_owned()),
                (Field::Modality, "CT".to_owned()),
            ]
            .into(),
            limit: 5,
        };
        let o = studies(&q);
        assert_eq!(
            value(&o, tags::QUERY_RETRIEVE_LEVEL).as_deref(),
            Some("STUDY")
        );
        assert_eq!(
            value(&o, tags::STUDY_INSTANCE_UID).as_deref(),
            Some("1.2.3")
        );
        assert_eq!(value(&o, tags::PATIENT_ID).as_deref(), Some("A*B"));
        assert_eq!(
            value(&o, tags::ISSUER_OF_PATIENT_ID).as_deref(),
            Some("HOSP")
        );
        assert_eq!(
            value(&o, tags::STUDY_DATE).as_deref(),
            Some("20240301-20240331")
        );
        assert_eq!(value(&o, tags::PATIENT_NAME).as_deref(), Some("山田*"));
        assert_eq!(value(&o, tags::MODALITIES_IN_STUDY).as_deref(), Some("CT"));
        for &t in attributes::STUDY {
            assert!(o.get(t).is_some(), "return key {t}");
        }
        assert_eq!(value(&o, tags::STUDY_DESCRIPTION).as_deref(), Some(""));
    }

    #[test]
    fn non_ascii_values_survive_encoding() {
        let q = StudyQuery {
            patterns: [(Field::PatientName, "山田^太郎".to_owned())].into(),
            ..StudyQuery::all(1)
        };
        let ts = dicom_transfer_syntax_registry::entries::EXPLICIT_VR_LITTLE_ENDIAN.erased();
        let mut bytes = Vec::new();
        studies(&q)
            .write_dataset_with_ts(&mut bytes, &ts)
            .expect("encodes");
        let back = InMemDicomObject::read_dataset_with_ts(&bytes[..], &ts).expect("decodes");
        assert_eq!(
            value(&back, tags::PATIENT_NAME).as_deref(),
            Some("山田^太郎")
        );
    }

    #[test]
    fn missing_or_empty_parent_uids_are_filled() {
        let uid = Uid::parse("1.2").expect("UID");
        let mut o = identifier(Level::Series, &[tags::STUDY_INSTANCE_UID]);
        fill(&mut o, tags::STUDY_INSTANCE_UID, &uid);
        assert_eq!(value(&o, tags::STUDY_INSTANCE_UID).as_deref(), Some("1.2"));
        let mut kept = InMemDicomObject::new_empty();
        set(&mut kept, tags::STUDY_INSTANCE_UID, "9.9");
        fill(&mut kept, tags::STUDY_INSTANCE_UID, &uid);
        assert_eq!(
            value(&kept, tags::STUDY_INSTANCE_UID).as_deref(),
            Some("9.9")
        );
    }
}
