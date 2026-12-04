//! Synthetic, PHI-free DICOM Part 10 files.
//!
//! The standard fixture covers the cases the filesystem must handle: several patients, one
//! `PatientID` under two issuers, a name with `/`, a Japanese name, a partial study date, a
//! pre-1970 date, a time zone offset, an SR series without numbers or series time, and
//! instance-level times.

use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::{tags, uids};
use dicom_object::{FileMetaTableBuilder, InMemDicomObject};

const ROOT: &str = "2.25.1000";

/// UID of fixture study `n`.
pub fn study_uid(n: u32) -> String {
    format!("{ROOT}.{n}")
}

/// One patient and study, with the series below it.
#[derive(Debug, Clone, Copy)]
struct StudySpec {
    n: u32,
    patient: (&'static str, &'static str, Option<&'static str>),
    date: &'static str,
    time: &'static str,
    description: &'static str,
    tz: Option<&'static str>,
    series: &'static [SeriesSpec],
}

#[derive(Debug, Clone, Copy)]
struct SeriesSpec {
    modality: &'static str,
    /// Whether the series has its own `SeriesDate` and `SeriesTime` (the study values).
    dated: bool,
    number: Option<&'static str>,
    description: Option<&'static str>,
    instances: &'static [InstanceSpec],
}

#[derive(Debug, Clone, Copy)]
struct InstanceSpec {
    number: Option<&'static str>,
    acquired: Option<&'static str>,
    acquisition: Option<(&'static str, &'static str)>,
    content: Option<(&'static str, &'static str)>,
}

const PLAIN: InstanceSpec = InstanceSpec {
    number: None,
    acquired: None,
    acquisition: None,
    content: None,
};

const STUDIES: &[StudySpec] = &[
    StudySpec {
        n: 1,
        patient: ("DOE^JOHN", "P001", None),
        date: "20240301",
        time: "101500",
        description: "CHEST CT",
        tz: None,
        series: &[
            SeriesSpec {
                modality: "CT",
                dated: true,
                number: Some("2"),
                description: Some("AXIAL"),
                instances: &[
                    InstanceSpec {
                        number: Some("1"),
                        acquisition: Some(("20240301", "102101")),
                        ..PLAIN
                    },
                    InstanceSpec {
                        number: Some("2"),
                        acquisition: Some(("20240301", "102102")),
                        ..PLAIN
                    },
                    InstanceSpec {
                        number: Some("3"),
                        acquisition: Some(("20240301", "102103")),
                        ..PLAIN
                    },
                ],
            },
            SeriesSpec {
                modality: "SR",
                dated: false,
                number: None,
                description: None,
                instances: &[InstanceSpec {
                    content: Some(("20240302", "080000")),
                    ..PLAIN
                }],
            },
        ],
    },
    StudySpec {
        n: 2,
        patient: ("DOE^JOHN", "P001", None),
        date: "20240415",
        time: "090000",
        description: "BRAIN MR",
        tz: None,
        series: &[SeriesSpec {
            modality: "MR",
            dated: true,
            number: Some("1"),
            description: Some("T1"),
            instances: &[
                InstanceSpec {
                    number: Some("1"),
                    ..PLAIN
                },
                InstanceSpec {
                    number: Some("2"),
                    ..PLAIN
                },
            ],
        }],
    },
    StudySpec {
        n: 3,
        patient: ("DOE^JANE", "P001", Some("OTHER")),
        date: "20230610",
        time: "143000",
        description: "ABDOMEN CT",
        tz: None,
        series: &[SeriesSpec {
            modality: "CT",
            dated: true,
            number: Some("1"),
            description: Some("ABD"),
            instances: &[InstanceSpec {
                number: Some("1"),
                ..PLAIN
            }],
        }],
    },
    StudySpec {
        n: 4,
        patient: ("O/BRIEN^PAT", "P002", Some("HOSP")),
        date: "2023",
        time: "",
        description: "../../etc",
        tz: Some("+0100"),
        series: &[SeriesSpec {
            modality: "US",
            dated: true,
            number: Some("1"),
            description: Some("CINE"),
            instances: &[InstanceSpec {
                number: Some("1"),
                acquired: Some("20230102030405.123+0100"),
                ..PLAIN
            }],
        }],
    },
    StudySpec {
        n: 5,
        patient: ("山田^太郎", "P003", None),
        date: "19650720",
        time: "0800",
        description: "HAND",
        tz: None,
        series: &[SeriesSpec {
            modality: "DX",
            dated: true,
            number: Some("1"),
            description: None,
            instances: &[InstanceSpec {
                number: Some("1"),
                ..PLAIN
            }],
        }],
    },
];

/// The standard fixture as Part 10 files, in a stable order.
pub fn standard() -> Vec<Vec<u8>> {
    let mut files = Vec::new();
    for s in STUDIES {
        for (si, series) in (1..).zip(s.series) {
            for (ii, inst) in (1..).zip(series.instances) {
                files.push(file(s, series, inst, si, ii));
            }
        }
    }
    files
}

fn sop_class(modality: &str) -> &'static str {
    match modality {
        "CT" => uids::CT_IMAGE_STORAGE,
        "MR" => uids::MR_IMAGE_STORAGE,
        "US" => uids::ULTRASOUND_IMAGE_STORAGE,
        "DX" => uids::DIGITAL_X_RAY_IMAGE_STORAGE_FOR_PRESENTATION,
        _ => uids::BASIC_TEXT_SR_STORAGE,
    }
}

fn file(s: &StudySpec, series: &SeriesSpec, inst: &InstanceSpec, si: u32, ii: u32) -> Vec<u8> {
    let study = study_uid(s.n);
    let series_uid = format!("{study}.{si}");
    let (name, id, issuer) = s.patient;
    let mut o = InMemDicomObject::new_empty();
    let mut put = |tag: Tag, vr: VR, v: &str| {
        if !v.is_empty() {
            o.put(DataElement::new(tag, vr, PrimitiveValue::from(v)));
        }
    };
    put(tags::SPECIFIC_CHARACTER_SET, VR::CS, "ISO_IR 192");
    put(tags::SOP_CLASS_UID, VR::UI, sop_class(series.modality));
    put(
        tags::SOP_INSTANCE_UID,
        VR::UI,
        &format!("{series_uid}.{ii}"),
    );
    put(tags::STUDY_INSTANCE_UID, VR::UI, &study);
    put(tags::SERIES_INSTANCE_UID, VR::UI, &series_uid);
    put(tags::PATIENT_NAME, VR::PN, name);
    put(tags::PATIENT_ID, VR::LO, id);
    put(
        tags::ISSUER_OF_PATIENT_ID,
        VR::LO,
        issuer.unwrap_or_default(),
    );
    put(tags::PATIENT_BIRTH_DATE, VR::DA, "19500101");
    put(tags::STUDY_DATE, VR::DA, s.date);
    put(tags::STUDY_TIME, VR::TM, s.time);
    put(tags::STUDY_DESCRIPTION, VR::LO, s.description);
    put(
        tags::TIMEZONE_OFFSET_FROM_UTC,
        VR::SH,
        s.tz.unwrap_or_default(),
    );
    put(tags::ACCESSION_NUMBER, VR::SH, &format!("ACC{}", s.n));
    put(tags::STUDY_ID, VR::SH, &s.n.to_string());
    put(tags::MODALITY, VR::CS, series.modality);
    put(
        tags::SERIES_NUMBER,
        VR::IS,
        series.number.unwrap_or_default(),
    );
    put(
        tags::SERIES_DESCRIPTION,
        VR::LO,
        series.description.unwrap_or_default(),
    );
    if series.dated {
        put(tags::SERIES_DATE, VR::DA, s.date);
        put(tags::SERIES_TIME, VR::TM, s.time);
    }
    put(
        tags::INSTANCE_NUMBER,
        VR::IS,
        inst.number.unwrap_or_default(),
    );
    put(
        tags::ACQUISITION_DATE_TIME,
        VR::DT,
        inst.acquired.unwrap_or_default(),
    );
    let (ad, at) = inst.acquisition.unwrap_or_default();
    put(tags::ACQUISITION_DATE, VR::DA, ad);
    put(tags::ACQUISITION_TIME, VR::TM, at);
    let (cd, ct) = inst.content.unwrap_or_default();
    put(tags::CONTENT_DATE, VR::DA, cd);
    put(tags::CONTENT_TIME, VR::TM, ct);
    if series.modality != "SR" {
        image(&mut o, si * 100 + ii);
    }
    let meta = FileMetaTableBuilder::new().transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN);
    let f = o.with_meta(meta).expect("fixture metadata is complete");
    let mut out = Vec::new();
    f.write_all(&mut out).expect("writing to memory succeeds");
    out
}

fn image(o: &mut InMemDicomObject, seed: u32) {
    let us = |v: u16| PrimitiveValue::from(v);
    o.put(DataElement::new(tags::SAMPLES_PER_PIXEL, VR::US, us(1)));
    o.put(DataElement::new(
        tags::PHOTOMETRIC_INTERPRETATION,
        VR::CS,
        PrimitiveValue::from("MONOCHROME2"),
    ));
    o.put(DataElement::new(tags::ROWS, VR::US, us(4)));
    o.put(DataElement::new(tags::COLUMNS, VR::US, us(4)));
    o.put(DataElement::new(tags::BITS_ALLOCATED, VR::US, us(16)));
    o.put(DataElement::new(tags::BITS_STORED, VR::US, us(12)));
    o.put(DataElement::new(tags::HIGH_BIT, VR::US, us(11)));
    o.put(DataElement::new(tags::PIXEL_REPRESENTATION, VR::US, us(0)));
    let pixels: Vec<u8> = (0..32u32)
        .map(|i| u8::try_from((seed * 7 + i) % 251).unwrap_or(0))
        .collect();
    o.put(DataElement::new(
        tags::PIXEL_DATA,
        VR::OW,
        PrimitiveValue::from(pixels),
    ));
}

/// Rows of the image of [`noise`].
const NOISE_ROWS: u16 = 256;

/// A secondary capture instance of 16-bit noise in 256 rows, with about `bytes` bytes of pixel
/// data and at least one column.
///
/// Its UIDs are study `prefix`, series `prefix.1` and instance `prefix.1.n`. The noise does not
/// compress, so transfer measurements do not depend on compression.
pub fn noise(prefix: &str, n: u32, bytes: usize) -> Vec<u8> {
    let rows = usize::from(NOISE_ROWS);
    let columns = (bytes / (2 * rows)).max(1);
    let len = 2 * rows * columns;
    let series = format!("{prefix}.1");
    let mut o = InMemDicomObject::new_empty();
    let mut put = |tag: Tag, vr: VR, v: PrimitiveValue| o.put(DataElement::new(tag, vr, v));
    let text = |v: &str| PrimitiveValue::from(v);
    let us = |v: u16| PrimitiveValue::from(v);
    put(
        tags::SOP_CLASS_UID,
        VR::UI,
        text(uids::MULTI_FRAME_GRAYSCALE_WORD_SECONDARY_CAPTURE_IMAGE_STORAGE),
    );
    put(
        tags::SOP_INSTANCE_UID,
        VR::UI,
        text(&format!("{series}.{n}")),
    );
    put(tags::STUDY_INSTANCE_UID, VR::UI, text(prefix));
    put(tags::SERIES_INSTANCE_UID, VR::UI, text(&series));
    put(tags::PATIENT_NAME, VR::PN, text("SPEED^TEST"));
    put(tags::PATIENT_ID, VR::LO, text("SPEED"));
    put(tags::STUDY_DATE, VR::DA, text("20240101"));
    put(tags::MODALITY, VR::CS, text("OT"));
    put(tags::INSTANCE_NUMBER, VR::IS, text(&n.to_string()));
    put(tags::SAMPLES_PER_PIXEL, VR::US, us(1));
    put(
        tags::PHOTOMETRIC_INTERPRETATION,
        VR::CS,
        text("MONOCHROME2"),
    );
    put(tags::NUMBER_OF_FRAMES, VR::IS, text("1"));
    put(tags::ROWS, VR::US, us(NOISE_ROWS));
    put(
        tags::COLUMNS,
        VR::US,
        us(u16::try_from(columns).expect("at most 65535 columns")),
    );
    put(tags::BITS_ALLOCATED, VR::US, us(16));
    put(tags::BITS_STORED, VR::US, us(16));
    put(tags::HIGH_BIT, VR::US, us(15));
    put(tags::PIXEL_REPRESENTATION, VR::US, us(0));
    let mut state = u64::from(n) | 0x9E37_79B9_7F4A_7C15;
    let pixels: Vec<u8> = (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
        .collect();
    put(tags::PIXEL_DATA, VR::OW, PrimitiveValue::from(pixels));
    let meta = FileMetaTableBuilder::new().transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN);
    let f = o.with_meta(meta).expect("fixture metadata is complete");
    let mut out = Vec::with_capacity(len + 1024);
    f.write_all(&mut out).expect("writing to memory succeeds");
    out
}

/// `file` with SOP Instance UID `instance`, written again in transfer syntax `syntax`.
pub fn recoded(file: &[u8], instance: &str, syntax: &str) -> Vec<u8> {
    let mut f = dicom_object::OpenFileOptions::new()
        .from_reader(&file[128..])
        .expect("a fixture file");
    f.put(DataElement::new(
        tags::SOP_INSTANCE_UID,
        VR::UI,
        PrimitiveValue::from(instance),
    ));
    f.update_meta(|m| {
        m.media_storage_sop_instance_uid = instance.into();
        m.transfer_syntax = syntax.into();
    });
    let mut out = Vec::new();
    f.write_all(&mut out).expect("writing to memory succeeds");
    out
}
