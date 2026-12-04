//! Validation of uploaded Part 10 files.

use std::io::Cursor;

use dicom_core::{
    DataElement, Length, PrimitiveValue, Tag, VR,
    value::{PixelFragmentSequence, Value},
};
use dicom_dictionary_std::{tags, uids};
use dicom_object::{FileMetaTableBuilder, InMemDicomObject};
use dicomfs::domain::{Invalid, Item, Uid, identify, validate};
use dicomfs::testkit::{Archive, fixture};
use proptest::{prelude::any, sample::Index};

const LIMIT: u64 = 1 << 30;

fn check(f: &[u8]) -> Result<Item, Invalid> {
    validate(Cursor::new(f), LIMIT)
}

fn reason(r: Result<Item, Invalid>) -> &'static str {
    match r {
        Err(Invalid::Malformed { reason, .. }) => reason,
        other => panic!("expected a malformed file, got {other:?}"),
    }
}

fn el(tag: Tag, vr: VR, v: &str) -> DataElement<InMemDicomObject> {
    DataElement::new(tag, vr, PrimitiveValue::from(v))
}

fn object(instance: &str) -> InMemDicomObject {
    InMemDicomObject::from_element_iter([
        el(tags::SPECIFIC_CHARACTER_SET, VR::CS, "ISO_IR 192"),
        el(tags::SOP_CLASS_UID, VR::UI, uids::CT_IMAGE_STORAGE),
        el(tags::SOP_INSTANCE_UID, VR::UI, instance),
        el(tags::PATIENT_ID, VR::LO, "山田-1"),
        el(tags::STUDY_INSTANCE_UID, VR::UI, "1.2.3"),
        el(tags::SERIES_INSTANCE_UID, VR::UI, "1.2.3.4"),
    ])
}

fn part10(o: InMemDicomObject, meta: FileMetaTableBuilder) -> Vec<u8> {
    let mut out = Vec::new();
    o.with_meta(meta)
        .expect("complete meta")
        .write_all(&mut out)
        .expect("write to memory");
    out
}

fn with_ts(o: InMemDicomObject, ts: &str) -> Vec<u8> {
    part10(o, FileMetaTableBuilder::new().transfer_syntax(ts))
}

/// Offsets of the top-level element boundaries of a flat Explicit VR Little Endian data set.
fn boundaries(f: &[u8], start: usize) -> Vec<usize> {
    let mut at = start;
    let mut out = vec![at];
    while at < f.len() {
        let long = matches!(
            &f[at + 4..at + 6],
            b"OB"
                | b"OD"
                | b"OF"
                | b"OL"
                | b"OV"
                | b"OW"
                | b"SQ"
                | b"SV"
                | b"UC"
                | b"UN"
                | b"UR"
                | b"UT"
                | b"UV"
        );
        let n = |r: std::ops::Range<usize>| -> usize {
            f[r].iter()
                .rev()
                .fold(0, |acc, b| acc * 256 + usize::from(*b))
        };
        at += if long {
            12 + n(at + 8..at + 12)
        } else {
            8 + n(at + 6..at + 8)
        };
        out.push(at);
    }
    out
}

#[test]
fn every_fixture_file_is_valid_and_keeps_its_identity() {
    let mut archive = Archive::default();
    for f in fixture::standard() {
        let item = check(&f).expect("valid fixture");
        let group = u32::from_le_bytes(f[140..144].try_into().expect("4 bytes"));
        assert_eq!(item.data_offset, 144 + u64::from(group));
        assert_eq!(item.len, f.len() as u64);
        assert_eq!(item.syntax.as_str(), uids::EXPLICIT_VR_LITTLE_ENDIAN);
        let key = archive.insert(f).expect("fixture parses");
        assert_eq!(item.key, key);
        let study = archive
            .studies()
            .into_iter()
            .find(|s| s.uid == key.study)
            .expect("study");
        assert_eq!(item.patient, study.patient);
    }
}

#[test]
fn only_cuts_at_top_level_boundaries_can_pass() {
    for f in fixture::standard() {
        let start = usize::try_from(check(&f).expect("valid").data_offset).expect("small");
        let cuts = boundaries(&f, start);
        assert_eq!(cuts.last(), Some(&f.len()));
        for cut in 0..f.len() {
            if check(&f[..cut]).is_ok() {
                assert!(cuts.contains(&cut), "cut at {cut} of {} passed", f.len());
            }
        }
    }
}

#[test]
fn a_cut_inside_the_pixel_data_fails() {
    let f = fixture::standard().remove(0);
    assert!(matches!(
        check(&f[..f.len() - 1]),
        Err(Invalid::Malformed { .. })
    ));
}

#[test]
fn trailing_bytes_fail() {
    let mut f = fixture::standard().remove(0);
    f.extend_from_slice(&[0; 4]);
    assert!(check(&f).is_err());
}

#[test]
fn an_attribute_after_the_pixel_data_fails_as_out_of_order() {
    let mut f = fixture::standard().remove(0);
    f.extend_from_slice(&[0x08, 0, 0x18, 0, b'U', b'I', 6, 0]);
    f.extend_from_slice(b"1.2.3\0");
    assert_eq!(reason(check(&f)), "attributes out of order");
}

#[test]
fn non_dicom_content_fails() {
    assert_eq!(reason(check(b"")), "no DICM prefix");
    assert_eq!(reason(check(b"hello\n")), "no DICM prefix");
    let mut f = vec![0; 128];
    f.extend_from_slice(b"DICM");
    assert!(check(&f).is_err());
}

#[test]
fn a_file_over_the_limit_fails_before_parsing() {
    let f = fixture::standard().remove(0);
    let limit = f.len() as u64 - 1;
    assert!(matches!(
        validate(Cursor::new(&f), limit),
        Err(Invalid::TooLarge { limit: l }) if l == limit
    ));
    assert!(validate(Cursor::new(&f), f.len() as u64).is_ok());
}

#[test]
fn meta_and_data_set_must_name_the_same_instance_and_class() {
    let changed = |from: &str, to: &str| {
        let mut f = with_ts(object("1.2.3.4.5"), uids::EXPLICIT_VR_LITTLE_ENDIAN);
        let at = f
            .windows(from.len())
            .position(|w| w == from.as_bytes())
            .expect("UID in the meta group");
        f[at..at + to.len()].copy_from_slice(to.as_bytes());
        check(&f)
    };
    assert_eq!(
        reason(changed("1.2.3.4.5", "1.2.3.4.6")),
        "meta SOP instance differs from the data set"
    );
    assert_eq!(
        reason(changed(uids::CT_IMAGE_STORAGE, uids::MR_IMAGE_STORAGE)),
        "meta SOP class differs from the data set"
    );
}

#[test]
fn a_path_like_instance_uid_fails() {
    let f = with_ts(object("../../x"), uids::EXPLICIT_VR_LITTLE_ENDIAN);
    match check(&f) {
        Err(Invalid::Attribute(e)) => assert_eq!(e.tag, tags::SOP_INSTANCE_UID),
        other => panic!("expected an attribute error, got {other:?}"),
    }
}

#[test]
fn the_patient_id_is_decoded_with_the_declared_character_set() {
    let item = check(&with_ts(
        object("1.2.3.4.5"),
        uids::EXPLICIT_VR_LITTLE_ENDIAN,
    ))
    .expect("valid");
    assert_eq!(item.patient.id, "山田-1");
    assert_eq!(item.key.instance, Uid::parse("1.2.3.4.5").expect("UID"));
}

fn nested(instance: &str) -> InMemDicomObject {
    let mut o = object(instance);
    let inner = InMemDicomObject::from_element_iter([el(tags::CODE_VALUE, VR::SH, "T-D1100")]);
    let item = InMemDicomObject::from_element_iter([
        el(tags::CODE_MEANING, VR::LO, "head"),
        DataElement::new(
            tags::ANATOMIC_REGION_MODIFIER_SEQUENCE,
            VR::SQ,
            Value::new_sequence(vec![inner], Length::UNDEFINED),
        ),
    ]);
    o.put(DataElement::new(
        tags::CONTENT_SEQUENCE,
        VR::SQ,
        Value::new_sequence(vec![item.clone(), item], Length::UNDEFINED),
    ));
    o
}

#[test]
fn nested_sequences_pass_in_each_uncompressed_syntax_and_fail_when_cut() {
    for ts in [
        uids::IMPLICIT_VR_LITTLE_ENDIAN,
        uids::EXPLICIT_VR_LITTLE_ENDIAN,
        "1.2.840.10008.1.2.2",
    ] {
        let f = with_ts(nested("1.2.3.4.5"), ts);
        let item = check(&f).unwrap_or_else(|e| panic!("{ts}: {e}"));
        assert_eq!(item.syntax.as_str(), ts);
        assert_eq!(item.patient.id, "山田-1");
        let end = f.len() - 8;
        assert!(
            check(&f[..end]).is_err(),
            "{ts}: cut before the last delimiter"
        );
    }
}

#[test]
fn encapsulated_pixel_data_passes_and_fails_when_cut() {
    let mut o = object("1.2.3.4.5");
    o.put(DataElement::new(
        tags::PIXEL_DATA,
        VR::OB,
        PixelFragmentSequence::new(vec![0_u32], vec![vec![0xFF, 0xD8, 0xFF, 0xD9]]),
    ));
    let f = with_ts(o, uids::JPEG_BASELINE8_BIT);
    check(&f).expect("valid");
    for cut in [f.len() - 1, f.len() - 8, f.len() - 9, f.len() - 20] {
        assert!(check(&f[..cut]).is_err(), "cut at {cut}");
    }
}

#[test]
fn a_deflated_data_set_fails() {
    let mut f = with_ts(object("1.2.3.4.5"), uids::EXPLICIT_VR_LITTLE_ENDIAN);
    let at = f
        .windows(uids::EXPLICIT_VR_LITTLE_ENDIAN.len())
        .position(|w| w == uids::EXPLICIT_VR_LITTLE_ENDIAN.as_bytes())
        .expect("transfer syntax in the meta group");
    let deflated = b"1.2.840.10008.1.2.1.99";
    assert_eq!(f[at + 19], 0, "UID padding leaves room");
    f.splice(at..at + 20, deflated.iter().copied());
    let group_at = 140;
    let group = u32::from_le_bytes(f[group_at..group_at + 4].try_into().expect("4 bytes")) + 2;
    f[group_at..group_at + 4].copy_from_slice(&group.to_le_bytes());
    let len_at = at - 2;
    f[len_at..at].copy_from_slice(&22_u16.to_le_bytes());
    assert_eq!(reason(check(&f)), "unsupported transfer syntax");
}

proptest::proptest! {
    #[test]
    fn fuzz_damaged_files_fail_or_keep_their_size(
        file in 0..9_usize,
        cut in any::<Index>(),
        flips in proptest::collection::vec((any::<Index>(), any::<u8>()), 0..8),
    ) {
        let mut f = fixture::standard().swap_remove(file);
        for (i, b) in flips {
            let at = i.index(f.len());
            f[at] = b;
        }
        f.truncate(cut.index(f.len() + 1));
        if let Ok(item) = check(&f) {
            proptest::prop_assert_eq!(item.len, f.len() as u64);
            proptest::prop_assert!(item.data_offset <= item.len);
        }
    }

    #[test]
    fn fuzz_random_content_after_the_prefix_never_panics(
        body in proptest::collection::vec(any::<u8>(), 0..512),
    ) {
        let mut f = vec![0; 128];
        f.extend_from_slice(b"DICM");
        f.extend_from_slice(&body);
        let _ = check(&f);
    }
}

fn identity(f: &[u8]) -> Result<Item, Invalid> {
    identify(Cursor::new(f), LIMIT)
}

/// Offset of the end of the top-level Series Instance UID element.
fn series_end(f: &[u8], start: usize) -> usize {
    let cuts = boundaries(f, start);
    let at = cuts
        .iter()
        .position(|&b| f[b..b + 4] == [0x20, 0, 0x0E, 0])
        .expect("Series Instance UID");
    cuts[at + 1]
}

#[test]
fn identify_reads_the_same_identity_as_validate() {
    for f in fixture::standard() {
        assert_eq!(identity(&f).expect("identity"), check(&f).expect("valid"));
    }
}

#[test]
fn identify_passes_exactly_the_cuts_after_the_series_uid() {
    for f in fixture::standard() {
        let full = check(&f).expect("valid");
        let start = usize::try_from(full.data_offset).expect("small");
        let end = series_end(&f, start);
        for cut in 0..f.len() {
            match identity(&f[..cut]) {
                Ok(item) => {
                    assert!(cut >= end, "cut at {cut} before {end} passed");
                    assert_eq!(item.key, full.key);
                    assert_eq!(item.len, cut as u64);
                }
                Err(_) => assert!(cut < end, "cut at {cut} after {end} failed"),
            }
        }
    }
}

#[test]
fn identify_refuses_files_without_an_identity() {
    assert_eq!(reason(identity(b"")), "no DICM prefix");
    assert_eq!(reason(identity(b"hello\n")), "no DICM prefix");
    let mut f = vec![0; 128];
    f.extend_from_slice(b"DICM");
    assert!(identity(&f).is_err());
    let f = with_ts(object("../../x"), uids::EXPLICIT_VR_LITTLE_ENDIAN);
    assert!(matches!(identity(&f), Err(Invalid::Attribute(e)) if e.tag == tags::SOP_INSTANCE_UID));
    let mut o = object("1.2.3.4.5");
    o.remove_element(tags::SERIES_INSTANCE_UID);
    let f = with_ts(o, uids::EXPLICIT_VR_LITTLE_ENDIAN);
    assert!(
        matches!(identity(&f), Err(Invalid::Attribute(e)) if e.tag == tags::SERIES_INSTANCE_UID)
    );
}

#[test]
fn identify_ignores_the_meta_group_identity_and_the_limit_still_applies() {
    let mut f = with_ts(object("1.2.3.4.5"), uids::EXPLICIT_VR_LITTLE_ENDIAN);
    let at = f
        .windows(9)
        .position(|w| w == b"1.2.3.4.5")
        .expect("UID in the meta group");
    f[at..at + 9].copy_from_slice(b"1.2.3.4.6");
    assert!(check(&f).is_err());
    let item = identity(&f).expect("identity of the data set");
    assert_eq!(item.key.instance, Uid::parse("1.2.3.4.5").expect("UID"));
    let limit = f.len() as u64 - 1;
    assert!(matches!(
        identify(Cursor::new(&f), limit),
        Err(Invalid::TooLarge { .. })
    ));
}

proptest::proptest! {
    #[test]
    fn fuzz_damaged_files_never_panic_in_identify(
        file in 0..9_usize,
        cut in any::<Index>(),
        flips in proptest::collection::vec((any::<Index>(), any::<u8>()), 0..8),
    ) {
        let mut f = fixture::standard().swap_remove(file);
        for (i, b) in flips {
            let at = i.index(f.len());
            f[at] = b;
        }
        f.truncate(cut.index(f.len() + 1));
        if let Ok(item) = identity(&f) {
            proptest::prop_assert_eq!(item.len, f.len() as u64);
            proptest::prop_assert!(item.data_offset <= item.len);
        }
    }
}
