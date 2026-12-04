//! QIDO-RS search parameters and the conversion of DICOM JSON results to records.

use crate::domain::{BackendError, StudyQuery, Uid, attributes::RecordError};
use dicom_core::{DataElement, Tag, VR};
use dicom_object::InMemDicomObject;
use jiff::civil::Date;
use reqwest::Url;

/// Adds the search conditions of `q` and the study attribute list to `url`.
pub(crate) fn studies(url: &mut Url, q: &StudyQuery) {
    fields(url, crate::domain::attributes::STUDY);
    let mut p = url.query_pairs_mut();
    if let Some(uid) = &q.uid {
        p.append_pair("StudyInstanceUID", uid.as_str());
    }
    if let Some(patient) = &q.patient {
        p.append_pair("PatientID", &patient.id);
        if let Some(issuer) = &patient.issuer {
            p.append_pair("IssuerOfPatientID", issuer);
        }
    }
    if let Some(r) = q.dates {
        p.append_pair("StudyDate", &format!("{}-{}", da(r.first), da(r.last)));
    }
    for (f, pattern) in &q.patterns {
        p.append_pair(f.keyword(), pattern);
    }
}

/// Adds an attribute list to `url`.
pub(crate) fn fields(url: &mut Url, tags: &[Tag]) {
    let mut p = url.query_pairs_mut();
    for &t in tags {
        p.append_pair("includefield", &tag(t));
    }
}

fn tag(t: Tag) -> String {
    format!("{:04X}{:04X}", t.group(), t.element())
}

fn da(d: Date) -> String {
    d.strftime("%Y%m%d").to_string()
}

/// Parses a search response: a JSON array of DICOM JSON objects. An empty body is an empty
/// result. Objects that are not valid DICOM JSON are skipped.
///
/// Error texts give positions only, because server values can hold patient data.
pub(crate) fn records(body: &[u8]) -> Result<Vec<InMemDicomObject>, BackendError> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Vec::new());
    }
    let values: Vec<serde_json::Value> = serde_json::from_slice(body).map_err(|e| {
        BackendError::Protocol(format!(
            "search response is not a JSON array ({:?} error at line {}, column {})",
            e.classify(),
            e.line(),
            e.column()
        ))
    })?;
    let total = values.len();
    let out: Vec<InMemDicomObject> = values
        .into_iter()
        .filter_map(|v| dicom_json::from_value(v).ok())
        .collect();
    if out.len() < total {
        tracing::warn!(
            skipped = total - out.len(),
            "search results that are not DICOM JSON were skipped"
        );
    }
    Ok(out)
}

/// Converts objects to records, skipping those without valid UIDs.
pub(crate) fn convert<T>(
    objects: &[InMemDicomObject],
    f: fn(&InMemDicomObject) -> Result<T, RecordError>,
) -> Vec<T> {
    objects
        .iter()
        .filter_map(|o| {
            f(o).inspect_err(|e| tracing::warn!(error = %e, "skipped a search result"))
                .ok()
        })
        .collect()
}

/// Sets `tag` to `uid` when the server left it out: servers may omit the UIDs that the
/// request path already names.
pub(crate) fn fill(o: &mut InMemDicomObject, tag: Tag, uid: &Uid) {
    if o.get(tag).is_none() {
        o.put(DataElement::new(tag, VR::UI, uid.as_str()));
    }
}

#[cfg(test)]
mod tests {
    use crate::domain::{DateRange, Field, PatientKey, attributes};
    use dicom_dictionary_std::tags;
    use jiff::civil::date;

    use super::*;

    fn pairs(url: &Url) -> Vec<(String, String)> {
        url.query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }

    #[test]
    fn study_conditions_become_encoded_parameters() {
        let mut url = Url::parse("https://pacs.test/web/studies").expect("URL");
        let q = StudyQuery {
            uid: Some(Uid::parse("1.2.3").expect("UID")),
            patient: Some(PatientKey {
                id: "A&B=#\\/ C".into(),
                issuer: Some("X?".into()),
            }),
            dates: Some(DateRange {
                first: date(2024, 3, 1),
                last: date(2024, 3, 31),
            }),
            patterns: [(Field::PatientName, "DOE*&x".to_owned())].into(),
            limit: 5,
        };
        studies(&mut url, &q);
        let p = pairs(&url);
        assert_eq!(
            p.iter().filter(|(k, _)| k == "includefield").count(),
            attributes::STUDY.len()
        );
        assert!(p.contains(&("includefield".into(), "0020000D".into())));
        assert!(p.contains(&("PatientID".into(), "A&B=#\\/ C".into())));
        assert!(p.contains(&("IssuerOfPatientID".into(), "X?".into())));
        assert!(p.contains(&("PatientName".into(), "DOE*&x".into())));
        assert!(p.contains(&("StudyDate".into(), "20240301-20240331".into())));
        assert!(p.contains(&("StudyInstanceUID".into(), "1.2.3".into())));
        assert!(!url.as_str().contains("A&B"), "{url}");
    }

    #[test]
    fn invalid_objects_are_skipped_and_invalid_bodies_fail() {
        let body = br#"[
            {"0020000D": {"vr": "UI", "Value": ["1.2.3"]},
             "00100010": {"vr": "PN", "Value": [{"Alphabetic": "DOE^JANE"}]}},
            {"0020000D": {"vr": "XX", "Value": 7}},
            42
        ]"#;
        let objects = records(body).expect("an array");
        assert_eq!(objects.len(), 1);
        let s = convert(&objects, attributes::study);
        assert_eq!(s[0].patient_name.as_deref(), Some("DOE^JANE"));
        assert_eq!(records(b" \n").expect("empty"), []);
        let e = records(br#"{"secret": "DOE"}"#).expect_err("not an array");
        assert!(!e.to_string().contains("DOE"), "{e}");
    }

    #[test]
    fn missing_parent_uids_are_filled_and_present_ones_kept() {
        let mut o = InMemDicomObject::new_empty();
        let a = Uid::parse("1.2").expect("UID");
        fill(&mut o, tags::STUDY_INSTANCE_UID, &a);
        fill(
            &mut o,
            tags::STUDY_INSTANCE_UID,
            &Uid::parse("9.9").expect("UID"),
        );
        let v = o
            .get(tags::STUDY_INSTANCE_UID)
            .expect("set")
            .to_str()
            .expect("text");
        assert_eq!(v, "1.2");
    }

    mod arbitrary {
        use proptest::prelude::*;
        use serde_json::{Value, json};

        use super::*;

        const TAGS: &[&str] = &[
            "0020000D", "0020000E", "00080018", "00080016", "00100010", "00100020", "00100021",
            "00080020", "00080030", "00080021", "00080031", "00080022", "00080032", "00080060",
            "00080061", "00200011", "00200013", "0008103E", "00081030", "00201206", "00201208",
            "00201209", "00080201", "7FE00010", "XYZ",
        ];
        const VRS: &[&str] = &[
            "UI", "PN", "DA", "TM", "DT", "IS", "DS", "LO", "SH", "CS", "SQ", "US", "OB", "XX",
        ];

        fn scalar() -> impl Strategy<Value = Value> {
            prop_oneof![
                any::<String>().prop_map(Value::from),
                "[0-9.]{0,70}".prop_map(Value::from),
                "[0-9]{0,14}(\\.[0-9]{0,6})?([+-][0-9]{4})?".prop_map(Value::from),
                any::<i64>().prop_map(Value::from),
                any::<f64>().prop_map(Value::from),
                Just(Value::Null),
                any::<String>().prop_map(|s| json!({"Alphabetic": s})),
                Just(json!({"0020000D": {"vr": "UI", "Value": ["1.2"]}})),
            ]
        }

        fn object() -> impl Strategy<Value = Value> {
            let element = (
                proptest::sample::select(VRS),
                proptest::collection::vec(scalar(), 0..3),
                any::<bool>(),
            )
                .prop_map(|(vr, values, listed)| {
                    if listed {
                        json!({"vr": vr, "Value": values})
                    } else {
                        json!({"vr": vr, "Value": values.first().cloned()})
                    }
                });
            proptest::collection::btree_map(proptest::sample::select(TAGS), element, 0..12)
                .prop_map(|m| m.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
        }

        proptest! {
            #[test]
            fn search_results_become_records_or_are_skipped(
                objects in proptest::collection::vec(object(), 0..6)
            ) {
                let body = serde_json::to_vec(&objects).expect("JSON");
                let parsed = records(&body).expect("a JSON array");
                prop_assert!(parsed.len() <= objects.len());
                for f in [
                    |o: &InMemDicomObject| attributes::study(o).map(|s| s.uid),
                    |o: &InMemDicomObject| attributes::series(o).map(|s| s.uid),
                    |o: &InMemDicomObject| attributes::instance(o).map(|i| i.key.instance),
                ] {
                    prop_assert!(convert(&parsed, f).len() <= parsed.len());
                }
            }

            #[test]
            fn any_body_is_a_list_or_a_positional_error(body in any::<Vec<u8>>()) {
                if let Err(e) = records(&body) {
                    prop_assert!(matches!(e, BackendError::Protocol(_)));
                }
            }
        }
    }
}
