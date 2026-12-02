//! YAML views of DICOM data, for people and tools that do not read DICOM.
//!
//! The output is lossy. Standard attributes use their dictionary keyword; private,
//! unknown and repeating-group attributes use `"ggggeeee"` with their VR. Numbers become
//! numbers, complete dates and times become ISO text, and sequences become lists of maps.
//! Binary values follow the [`Bulk`] mode.
//!
//! All text from the server reaches the output only as YAML scalars, which the emitter
//! quotes; the comment line holds only a validated UID.

use dicom_core::{
    DataDictionary, PrimitiveValue, Tag, VR,
    dictionary::{DataDictionaryEntry, TagRange},
    value::Value as Dicom,
};
use dicom_dictionary_std::StandardDataDictionary;
use dicom_object::{InMemDicomObject, OpenFileOptions};
use dicomfs_core::{Instance, Series, Study, Uid};
use serde_norway::{Mapping, Value};
use sha2::{Digest, Sha256};

/// How binary values (OB, OW, OF, OD, OL, OV, UN, encapsulated pixel data) appear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bulk {
    /// The full value as one base64 line, up to the inline limit; a summary above it.
    Base64,
    /// Length and SHA-256.
    Summary,
    /// Only the VR.
    Omit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Yaml {
    pub bulk: Bulk,
    /// Largest binary value written as base64, in bytes.
    pub inline: u64,
}

/// Sequences nested deeper than this are summarized, so hostile input cannot exhaust the stack.
const DEPTH: usize = 32;

/// The content could not be rendered, for example because it is not a DICOM Part 10 file.
#[derive(Debug, thiserror::Error)]
#[error("cannot render YAML: {0}")]
pub struct Error(String);

/// Renders a Part 10 file. `uid` names the instance in the comment line.
pub fn instance(file: &[u8], uid: &Uid, opts: Yaml) -> Result<String, Error> {
    let body = file
        .get(128..)
        .filter(|b| b.starts_with(b"DICM"))
        .unwrap_or(file);
    let o = OpenFileOptions::new()
        .from_reader(body)
        .map_err(|e| Error(e.to_string()))?;
    let mut map = Mapping::new();
    map.insert(
        "TransferSyntaxUID".into(),
        o.meta().transfer_syntax().trim_end_matches('\0').into(),
    );
    map.extend(dataset(&o, opts, 0));
    document(&format!("SOPInstanceUID: {uid}"), map)
}

/// Renders the listing attributes of a study and its series.
pub fn study(s: &Study, series: &[Series]) -> Result<String, Error> {
    let mut m = Mapping::new();
    put(&mut m, "StudyInstanceUID", Some(s.uid.as_str()));
    put(&mut m, "PatientName", s.patient_name.as_deref());
    put(&mut m, "PatientID", Some(s.patient.id.as_str()));
    put(&mut m, "IssuerOfPatientID", s.patient.issuer.as_deref());
    put(
        &mut m,
        "PatientBirthDate",
        s.patient_birth_date.as_deref().map(date),
    );
    put(&mut m, "StudyDate", s.at.date.as_deref().map(date));
    put(&mut m, "StudyTime", s.at.time.as_deref().map(time));
    put(&mut m, "TimezoneOffsetFromUTC", s.tz.as_deref());
    put(&mut m, "StudyDescription", s.description.as_deref());
    put(&mut m, "AccessionNumber", s.accession.as_deref());
    if !s.modalities.is_empty() {
        put(&mut m, "ModalitiesInStudy", Some(s.modalities.clone()));
    }
    put(&mut m, "NumberOfStudyRelatedSeries", s.series_count);
    put(&mut m, "NumberOfStudyRelatedInstances", s.instance_count);
    let list: Vec<Value> = series
        .iter()
        .map(|x| Value::Mapping(series_map(x)))
        .collect();
    m.insert("series".into(), list.into());
    document(&format!("StudyInstanceUID: {}", s.uid), m)
}

/// Renders the listing attributes of a series and its instances.
pub fn series(s: &Series, items: &[Instance]) -> Result<String, Error> {
    let mut m = series_map(s);
    let list: Vec<Value> = items
        .iter()
        .map(|i| {
            let mut e = Mapping::new();
            put(&mut e, "SOPInstanceUID", Some(i.key.instance.as_str()));
            put(&mut e, "SOPClassUID", i.sop_class.as_ref().map(Uid::as_str));
            put(&mut e, "InstanceNumber", i.number);
            Value::Mapping(e)
        })
        .collect();
    m.insert("instances".into(), list.into());
    document(&format!("SeriesInstanceUID: {}", s.uid), m)
}

fn series_map(s: &Series) -> Mapping {
    let mut m = Mapping::new();
    put(&mut m, "SeriesInstanceUID", Some(s.uid.as_str()));
    put(&mut m, "Modality", s.modality.as_deref());
    put(&mut m, "SeriesNumber", s.number);
    put(&mut m, "SeriesDescription", s.description.as_deref());
    put(&mut m, "SeriesDate", s.at.date.as_deref().map(date));
    put(&mut m, "SeriesTime", s.at.time.as_deref().map(time));
    put(&mut m, "NumberOfSeriesRelatedInstances", s.instance_count);
    m
}

fn put<V: Into<Value>>(m: &mut Mapping, key: &str, v: Option<V>) {
    if let Some(v) = v {
        m.insert(key.into(), v.into());
    }
}

/// `title` must hold no line break; callers pass only validated UIDs.
fn document(title: &str, m: Mapping) -> Result<String, Error> {
    let body = serde_norway::to_string(&Value::Mapping(m)).map_err(|e| Error(e.to_string()))?;
    Ok(format!("# dicomfs yaml v1 (lossy). {title}\n{body}"))
}

fn dataset(o: &InMemDicomObject, opts: Yaml, depth: usize) -> Mapping {
    let mut m = Mapping::new();
    for e in o {
        let tag = e.header().tag;
        let vr = e.header().vr();
        let v = match e.value() {
            Dicom::Primitive(p) => primitive(vr, p, opts),
            Dicom::Sequence(s) if depth < DEPTH => s
                .items()
                .iter()
                .map(|i| Value::Mapping(dataset(i, opts, depth + 1)))
                .collect::<Vec<_>>()
                .into(),
            Dicom::Sequence(s) => {
                let mut d = Mapping::new();
                d.insert("items".into(), s.items().len().into());
                d.insert("omitted".into(), true.into());
                Value::Mapping(d)
            }
            Dicom::PixelSequence(p) => encapsulated(vr, p.offset_table(), p.fragments(), opts),
        };
        if let Some(k) = keyword(tag) {
            m.insert(k.into(), v);
        } else {
            let mut d = Mapping::new();
            d.insert("vr".into(), vr.to_string().into());
            d.insert("value".into(), v);
            m.insert(hex(tag).into(), Value::Mapping(d));
        }
    }
    m
}

/// The dictionary keyword of a standard attribute with a tag of its own.
fn keyword(tag: Tag) -> Option<&'static str> {
    let e = StandardDataDictionary.by_tag(tag)?;
    matches!(e.tag_range(), TagRange::Single(_)).then(|| e.alias())
}

fn hex(tag: Tag) -> String {
    format!("{:04X}{:04X}", tag.group(), tag.element())
}

fn primitive(vr: VR, p: &PrimitiveValue, opts: Yaml) -> Value {
    let many: Vec<Value> = match vr {
        VR::OB | VR::OW | VR::OF | VR::OD | VR::OL | VR::OV | VR::UN => {
            let bytes = p.to_bytes();
            return binary(vr, &[&bytes], None, opts);
        }
        VR::AT => match p {
            PrimitiveValue::Tags(t) => t.iter().map(|t| hex(*t).into()).collect(),
            _ => strings(p),
        },
        VR::US | VR::SS | VR::UL | VR::SL | VR::SV | VR::IS => p
            .to_multi_int::<i64>()
            .map_or_else(|_| strings(p), |v| v.into_iter().map(Value::from).collect()),
        VR::UV => p
            .to_multi_int::<u64>()
            .map_or_else(|_| strings(p), |v| v.into_iter().map(Value::from).collect()),
        VR::FL | VR::FD | VR::DS => p
            .to_multi_float64()
            .map_or_else(|_| strings(p), |v| v.into_iter().map(Value::from).collect()),
        VR::DA => texts(p).iter().map(|s| date(s)).collect(),
        VR::TM => texts(p).iter().map(|s| time(s)).collect(),
        _ => strings(p),
    };
    match <[Value; 1]>::try_from(many) {
        Ok([one]) => one,
        Err(many) if many.is_empty() => Value::Null,
        Err(many) => many.into(),
    }
}

fn texts(p: &PrimitiveValue) -> Vec<String> {
    p.to_multi_str()
        .iter()
        .map(|s| s.trim().to_owned())
        .collect()
}

fn strings(p: &PrimitiveValue) -> Vec<Value> {
    texts(p).into_iter().map(Value::from).collect()
}

fn encapsulated(vr: VR, table: &[u32], fragments: &[Vec<u8>], opts: Yaml) -> Value {
    let parts: Vec<&[u8]> = fragments.iter().map(Vec::as_slice).collect();
    let table = Value::from(table.iter().map(|o| Value::from(*o)).collect::<Vec<_>>());
    binary(vr, &parts, Some(table), opts)
}

/// A binary value of one or more parts; `table` marks encapsulated pixel data.
fn binary(vr: VR, parts: &[&[u8]], table: Option<Value>, opts: Yaml) -> Value {
    let length: u64 = parts.iter().map(|p| p.len() as u64).sum();
    let mut m = Mapping::new();
    m.insert("vr".into(), vr.to_string().into());
    let bulk = match opts.bulk {
        Bulk::Base64 if length > opts.inline => Bulk::Summary,
        b => b,
    };
    if bulk == Bulk::Omit {
        m.insert("omitted".into(), true.into());
        return Value::Mapping(m);
    }
    m.insert("length".into(), length.into());
    if bulk == Bulk::Summary {
        let mut h = Sha256::new();
        for p in parts {
            h.update(p);
        }
        m.insert("sha256".into(), digest(&h.finalize()).into());
        if table.is_some() {
            m.insert("fragments".into(), parts.len().into());
        }
        return Value::Mapping(m);
    }
    m.insert("encoding".into(), "base64".into());
    match table {
        Some(t) => {
            m.insert("offset_table".into(), t);
            let list: Vec<Value> = parts.iter().map(|p| base64(p).into()).collect();
            m.insert("fragments".into(), list.into());
        }
        None => {
            m.insert("data".into(), base64(parts.concat().as_slice()).into());
        }
    }
    Value::Mapping(m)
}

fn base64(b: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn digest(b: &[u8]) -> String {
    use std::fmt::Write as _;
    b.iter().fold(String::new(), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

/// `YYYYMMDD` as `YYYY-MM-DD`; other forms unchanged.
fn date(s: &str) -> Value {
    let s = s.trim();
    if s.len() == 8 && s.bytes().all(|b| b.is_ascii_digit()) {
        format!("{}-{}-{}", &s[..4], &s[4..6], &s[6..]).into()
    } else {
        s.into()
    }
}

/// `HHMMSS[.F]` as `HH:MM:SS[.F]`, `HHMM` as `HH:MM`; other forms unchanged.
fn time(s: &str) -> Value {
    let s = s.trim();
    let (whole, frac) = s.split_once('.').unwrap_or((s, ""));
    let digits = |t: &str| t.bytes().all(|b| b.is_ascii_digit());
    if !digits(whole) || !digits(frac) || (whole.len() != 6 && !frac.is_empty()) {
        return s.into();
    }
    match whole.len() {
        4 => format!("{}:{}", &whole[..2], &whole[2..]).into(),
        6 if frac.is_empty() => format!("{}:{}:{}", &whole[..2], &whole[2..4], &whole[4..]).into(),
        6 => format!("{}:{}:{}.{frac}", &whole[..2], &whole[2..4], &whole[4..]).into(),
        _ => s.into(),
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use dicom_core::{DataElement, DicomValue, dicom_value};
    use dicom_dictionary_std::{tags, uids};
    use dicom_object::FileMetaTableBuilder;

    use super::*;

    const ALL: Yaml = Yaml {
        bulk: Bulk::Base64,
        inline: u64::MAX,
    };

    fn uid() -> Uid {
        Uid::parse("1.2.3").expect("UID")
    }

    fn render(file: &[u8], opts: Yaml) -> Value {
        let text = instance(file, &uid(), opts).expect("renders");
        assert!(text.starts_with("# dicomfs yaml v1 (lossy). SOPInstanceUID: 1.2.3\n"));
        serde_norway::from_str(&text).expect("output is YAML")
    }

    fn file(o: InMemDicomObject) -> Vec<u8> {
        let meta = FileMetaTableBuilder::new()
            .transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
            .media_storage_sop_class_uid(uids::CT_IMAGE_STORAGE)
            .media_storage_sop_instance_uid("1.2.3");
        let mut out = Vec::new();
        o.with_meta(meta)
            .expect("meta")
            .write_all(&mut out)
            .expect("write");
        out
    }

    fn element(tag: Tag, vr: VR, v: impl Into<PrimitiveValue>) -> DataElement<InMemDicomObject> {
        DataElement::new(tag, vr, v.into())
    }

    fn pixels() -> Vec<u8> {
        (0..32u32)
            .map(|i| u8::try_from((101 * 7 + i) % 251).expect("byte"))
            .collect()
    }

    fn ct() -> Vec<u8> {
        dicomfs_testkit::fixture::standard().remove(0)
    }

    #[test]
    fn an_instance_reads_back_with_keywords_numbers_iso_dates_and_pixels() {
        let v = render(&ct(), ALL);
        assert_eq!(v["TransferSyntaxUID"], uids::EXPLICIT_VR_LITTLE_ENDIAN);
        assert_eq!(v["PatientName"], "DOE^JOHN");
        assert_eq!(v["StudyDate"], "2024-03-01");
        assert_eq!(v["StudyTime"], "10:15:00");
        assert_eq!(v["Rows"], 4);
        assert_eq!(v["SeriesNumber"], 2);
        let px = &v["PixelData"];
        assert_eq!(px["vr"], "OW");
        assert_eq!(px["length"], 32);
        let data = px["data"].as_str().expect("base64 text");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .expect("valid base64");
        assert_eq!(bytes, pixels());
    }

    #[test]
    fn bulk_modes_and_the_inline_limit_replace_the_data() {
        let sha = digest(&Sha256::digest(pixels()));
        let summary = Yaml {
            bulk: Bulk::Summary,
            inline: u64::MAX,
        };
        let px = render(&ct(), summary)["PixelData"].clone();
        assert_eq!(px["length"], 32);
        assert_eq!(px["sha256"], sha.as_str());
        assert!(px.get("data").is_none());

        let over = Yaml {
            bulk: Bulk::Base64,
            inline: 31,
        };
        let px = render(&ct(), over)["PixelData"].clone();
        assert_eq!(px["sha256"], sha.as_str());
        assert!(px.get("data").is_none());
        let at = Yaml {
            bulk: Bulk::Base64,
            inline: 32,
        };
        assert!(render(&ct(), at)["PixelData"].get("data").is_some());

        let omit = Yaml {
            bulk: Bulk::Omit,
            inline: u64::MAX,
        };
        let px = render(&ct(), omit)["PixelData"].clone();
        assert_eq!(px["omitted"], true);
        assert!(px.get("length").is_none());
        assert!(px.get("sha256").is_none());
    }

    #[test]
    fn private_repeating_and_nested_attributes_keep_their_structure() {
        let mut item = InMemDicomObject::new_empty();
        item.put(element(tags::SERIES_INSTANCE_UID, VR::UI, "1.2.3.4"));
        let mut o = InMemDicomObject::new_empty();
        o.put(element(tags::SOP_INSTANCE_UID, VR::UI, "1.2.3"));
        o.put(element(Tag(0x0009, 0x0010), VR::LO, "VENDOR"));
        o.put(element(Tag(0x0009, 0x1001), VR::LO, "PRIVATE VALUE"));
        o.put(element(Tag(0x6000, 0x0010), VR::US, 2_u16));
        o.put(element(Tag(0x6002, 0x0010), VR::US, 3_u16));
        o.put(DataElement::new(
            tags::PIXEL_SPACING,
            VR::DS,
            dicom_value!(Strs, ["0.5", "0.25"]),
        ));
        o.put(DataElement::new(
            tags::REFERENCED_SERIES_SEQUENCE,
            VR::SQ,
            DicomValue::new_sequence(vec![item], dicom_core::Length::UNDEFINED),
        ));
        o.put(element(tags::IMAGE_TYPE, VR::CS, ""));
        let v = render(&file(o), ALL);
        assert_eq!(v["00090010"]["value"], "VENDOR");
        assert_eq!(v["00091001"]["vr"], "LO");
        assert_eq!(v["00091001"]["value"], "PRIVATE VALUE");
        assert_eq!(v["60000010"]["value"], 2);
        assert_eq!(v["60020010"]["value"], 3);
        assert_eq!(v["PixelSpacing"][0], 0.5);
        assert_eq!(v["PixelSpacing"][1], 0.25);
        assert_eq!(
            v["ReferencedSeriesSequence"][0]["SeriesInstanceUID"],
            "1.2.3.4"
        );
        assert!(v["ImageType"].is_null());
    }

    #[test]
    fn deep_nesting_is_cut_off() {
        let mut o = InMemDicomObject::new_empty();
        o.put(element(tags::SOP_INSTANCE_UID, VR::UI, "1.2.3"));
        for _ in 0..DEPTH + 5 {
            let mut outer = InMemDicomObject::new_empty();
            outer.put(DataElement::new(
                tags::REFERENCED_SERIES_SEQUENCE,
                VR::SQ,
                DicomValue::new_sequence(vec![o], dicom_core::Length::UNDEFINED),
            ));
            o = outer;
        }
        let v = render(&file(o), ALL);
        let mut at = &v;
        for _ in 0..DEPTH {
            at = &at["ReferencedSeriesSequence"][0];
        }
        assert_eq!(at["ReferencedSeriesSequence"]["omitted"], true);
        assert_eq!(at["ReferencedSeriesSequence"]["items"], 1);
    }

    #[test]
    fn hostile_text_stays_a_value() {
        let evil = "X\n# comment\nPatientID: forged\n- list";
        let mut o = InMemDicomObject::new_empty();
        o.put(element(tags::SOP_INSTANCE_UID, VR::UI, "1.2.3"));
        o.put(element(tags::PATIENT_NAME, VR::PN, evil));
        o.put(element(tags::PATIENT_ID, VR::LO, "REAL"));
        let v = render(&file(o), ALL);
        assert_eq!(v["PatientName"], evil);
        assert_eq!(v["PatientID"], "REAL");
    }

    #[test]
    fn non_dicom_content_is_an_error() {
        assert!(instance(b"not dicom at all", &uid(), ALL).is_err());
        assert!(instance(&ct()[..400], &uid(), ALL).is_err());
    }

    #[test]
    fn only_complete_dates_and_times_are_rewritten() {
        assert_eq!(date("20240301"), "2024-03-01");
        assert_eq!(date("2023"), "2023");
        assert_eq!(date("2024.03.01"), "2024.03.01");
        assert_eq!(time("0800"), "08:00");
        assert_eq!(time("101500.123"), "10:15:00.123");
        assert_eq!(time("10"), "10");
        assert_eq!(time("1015.5"), "1015.5");
        assert_eq!(time("10:15:00"), "10:15:00");
    }

    proptest::proptest! {
        #[test]
        fn fuzz_damaged_files_render_as_yaml_or_fail(
            cut in proptest::prelude::any::<proptest::sample::Index>(),
            flips in proptest::collection::vec(
                (proptest::prelude::any::<proptest::sample::Index>(), proptest::prelude::any::<u8>()),
                0..6,
            ),
        ) {
            let mut f = ct();
            for (i, b) in flips {
                let at = i.index(f.len());
                f[at] = b;
            }
            f.truncate(cut.index(f.len() + 1));
            if let Ok(text) = instance(&f, &uid(), ALL) {
                proptest::prop_assert!(serde_norway::from_str::<Value>(&text).is_ok(), "{text}");
            }
        }
    }
}
