//! The DIMSE backend against a scripted server that misbehaves on purpose.

mod scp;

use std::time::{Duration, Instant};

use dicom_core::VR;
use dicom_dictionary_std::{tags, uids};
use dicom_object::{FileMetaTableBuilder, InMemDicomObject};
use dicom_transfer_syntax_registry::{TransferSyntax, entries};
use dicomfs::dimse::{Config, Dimse};
use dicomfs::domain::{
    Backend, BackendError, DateRange, InstanceKey, Item, PatientKey, Receipt, StudyQuery, Uid,
    Upload, UploadError, validate,
};
use jiff::civil::date;
use scp::{AE_TITLE, Get, Plan, Scp, Store, Then, el, text};

const STUDY: &str = "1.2.826.0.1.1";
const SERIES: &str = "1.2.826.0.1.1.2";
const INSTANCE: &str = "1.2.826.0.1.1.2.3";

fn config(scp: &Scp, called: &str, timeout: Duration, max_listing_bytes: u64) -> Config {
    Config {
        host: scp.addr.ip().to_string(),
        port: scp.addr.port(),
        called: called.into(),
        calling: "DICOMFS".into(),
        timeout,
        max_listing_bytes,
        keep: Duration::from_secs(5),
        tls: None,
        identity: None,
        allow_insecure: false,
    }
}

fn backend(scp: &Scp, called: &str, timeout: Duration, max_listing_bytes: u64) -> Dimse {
    Dimse::new(config(scp, called, timeout, max_listing_bytes)).expect("valid configuration")
}

fn client(scp: &Scp) -> Dimse {
    backend(scp, AE_TITLE, Duration::from_secs(5), 1 << 20)
}

fn keeping(scp: &Scp, keep: Duration) -> Dimse {
    let c = config(scp, AE_TITLE, Duration::from_secs(5), 1 << 20);
    Dimse::new(Config { keep, ..c }).expect("valid configuration")
}

fn uid(s: &str) -> Uid {
    Uid::parse(s).expect("UID")
}

fn study(n: u32, patient: &str) -> InMemDicomObject {
    InMemDicomObject::from_element_iter([
        el(tags::STUDY_INSTANCE_UID, VR::UI, format!("{STUDY}.{n}")),
        el(tags::PATIENT_ID, VR::LO, patient),
        el(tags::PATIENT_NAME, VR::PN, "DOE^JANE"),
        el(tags::STUDY_DATE, VR::DA, "20240305"),
    ])
}

fn key() -> InstanceKey {
    InstanceKey {
        study: uid(STUDY),
        series: uid(SERIES),
        instance: uid(INSTANCE),
    }
}

fn instance() -> InMemDicomObject {
    InMemDicomObject::from_element_iter([
        el(tags::SOP_CLASS_UID, VR::UI, uids::CT_IMAGE_STORAGE),
        el(tags::SOP_INSTANCE_UID, VR::UI, INSTANCE),
        el(tags::STUDY_INSTANCE_UID, VR::UI, STUDY),
        el(tags::SERIES_INSTANCE_UID, VR::UI, SERIES),
        el(tags::PATIENT_NAME, VR::PN, "DOE^JANE"),
        el(tags::PIXEL_DATA, VR::OW, vec![7_u8; 1000]),
    ])
}

/// `o` as it reads back after encoding, with odd-length values padded.
fn encoded(o: &InMemDicomObject) -> InMemDicomObject {
    let ts = entries::EXPLICIT_VR_LITTLE_ENDIAN.erased();
    let mut bytes = Vec::new();
    o.write_dataset_with_ts(&mut bytes, &ts).expect("encode");
    InMemDicomObject::read_dataset_with_ts(&bytes[..], &ts).expect("decode")
}

/// The C-FIND answer that names the SOP class of [`instance`].
fn class() -> Vec<InMemDicomObject> {
    vec![InMemDicomObject::from_element_iter([
        el(tags::SOP_CLASS_UID, VR::UI, uids::CT_IMAGE_STORAGE),
        el(tags::SOP_INSTANCE_UID, VR::UI, INSTANCE),
    ])]
}

#[tokio::test]
async fn a_rejected_association_is_unavailable() {
    let scp = Scp::start(Plan::default()).await;
    let b = backend(&scp, "SOMEONE_ELSE", Duration::from_secs(5), 1 << 20);
    let err = b.series(&uid(STUDY)).await.expect_err("rejected");
    assert!(
        matches!(&err, BackendError::Unavailable(m) if m.contains("rejected")),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_silent_server_times_out() {
    let scp = Scp::start(Plan {
        silent: true,
        ..Plan::default()
    })
    .await;
    let b = backend(&scp, AE_TITLE, Duration::from_millis(300), 1 << 20);
    let start = Instant::now();
    let err = b.series(&uid(STUDY)).await.expect_err("no answer");
    assert!(matches!(err, BackendError::Timeout), "{err:?}");
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn a_closed_port_is_unavailable() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    drop(listener);
    let b = Dimse::new(Config {
        host: "127.0.0.1".into(),
        port,
        called: AE_TITLE.into(),
        calling: "DICOMFS".into(),
        timeout: Duration::from_secs(5),
        max_listing_bytes: 1 << 20,
        keep: dicomfs::dimse::KEEP,
        tls: None,
        identity: None,
        allow_insecure: false,
    })
    .expect("valid configuration");
    let err = b.series(&uid(STUDY)).await.expect_err("refused");
    assert!(matches!(err, BackendError::Unavailable(_)), "{err:?}");
}

#[tokio::test]
async fn studies_send_the_conditions_and_skip_invalid_matches() {
    let mut matches = vec![study(1, "P1"), study(2, "P1")];
    matches.push(InMemDicomObject::from_element_iter([el(
        tags::STUDY_INSTANCE_UID,
        VR::UI,
        "../../etc",
    )]));
    matches.push(study(3, "P1*"));
    let scp = Scp::start(Plan {
        matches,
        ..Plan::default()
    })
    .await;
    let q = StudyQuery {
        patient: Some(PatientKey {
            id: "P1".into(),
            issuer: None,
        }),
        dates: Some(DateRange {
            first: date(2024, 3, 1),
            last: date(2024, 3, 31),
        }),
        ..StudyQuery::all(10)
    };
    let listing = client(&scp).studies(&q).await.expect("studies");
    let found: Vec<_> = listing.items.iter().map(|s| s.uid.to_string()).collect();
    assert_eq!(found, [format!("{STUDY}.1"), format!("{STUDY}.2")]);
    assert!(!listing.truncated);

    let sent = scp.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(text(&sent[0], tags::QUERY_RETRIEVE_LEVEL), "STUDY");
    assert_eq!(text(&sent[0], tags::PATIENT_ID), "P1");
    assert_eq!(text(&sent[0], tags::STUDY_DATE), "20240301-20240331");
    assert!(sent[0].get(tags::STUDY_DESCRIPTION).is_some(), "return key");
}

#[tokio::test]
async fn a_limit_cuts_the_listing() {
    let scp = Scp::start(Plan {
        matches: (1..=5).map(|n| study(n, "P1")).collect(),
        ..Plan::default()
    })
    .await;
    let listing = client(&scp)
        .studies(&StudyQuery::all(2))
        .await
        .expect("studies");
    assert_eq!(listing.items.len(), 2);
    assert!(listing.truncated);
}

#[tokio::test]
async fn an_unlimited_listing_counts_parent_uids_from_the_query() {
    let series = InMemDicomObject::from_element_iter([
        el(tags::SERIES_INSTANCE_UID, VR::UI, SERIES),
        el(tags::MODALITY, VR::CS, "CT"),
    ]);
    let scp = Scp::start(Plan {
        matches: vec![series],
        ..Plan::default()
    })
    .await;
    let found = client(&scp).series(&uid(STUDY)).await.expect("series");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].study, uid(STUDY));
    let sent = scp.requests();
    assert_eq!(text(&sent[0], tags::QUERY_RETRIEVE_LEVEL), "SERIES");
    assert_eq!(text(&sent[0], tags::STUDY_INSTANCE_UID), STUDY);
}

#[tokio::test]
async fn matches_over_the_byte_limit_fail() {
    let scp = Scp::start(Plan {
        matches: (1..=50).map(|n| study(n, "P1")).collect(),
        ..Plan::default()
    })
    .await;
    let b = backend(&scp, AE_TITLE, Duration::from_secs(5), 1000);
    let err = b
        .studies(&StudyQuery::all(100))
        .await
        .expect_err("too large");
    assert!(matches!(err, BackendError::TooLarge), "{err:?}");
}

#[tokio::test]
async fn failure_statuses_are_reported() {
    for (status, unavailable) in [(0xA700, true), (0xFE00, true), (0xC001, false)] {
        let scp = Scp::start(Plan {
            matches: vec![study(1, "P1")],
            find_status: status,
            ..Plan::default()
        })
        .await;
        let err = client(&scp)
            .studies(&StudyQuery::all(10))
            .await
            .expect_err("failure status");
        match err {
            BackendError::Unavailable(_) if unavailable => {}
            BackendError::Protocol(m) if !unavailable => assert!(m.contains("C001"), "{m}"),
            e => panic!("status {status:04X}: {e:?}"),
        }
    }
}

#[tokio::test]
async fn fetch_writes_a_part10_file_of_the_sent_data_set() {
    let scp = Scp::start(Plan {
        matches: class(),
        get: Get::Send {
            data_set: instance(),
            instance: INSTANCE.into(),
            copies: 1,
            status: 0,
        },
        ..Plan::default()
    })
    .await;
    let mut out = Vec::new();
    let n = client(&scp).fetch(&key(), &mut out).await.expect("fetch");
    assert_eq!(n, out.len() as u64);
    let file = dicom_object::OpenFileOptions::new()
        .from_reader(&out[128..])
        .expect("Part 10 file");
    assert_eq!(&out[128..132], b"DICM");
    assert_eq!(
        file.meta().transfer_syntax().trim_end_matches('\0'),
        uids::EXPLICIT_VR_LITTLE_ENDIAN
    );
    assert_eq!(
        file.meta()
            .media_storage_sop_class_uid()
            .trim_end_matches('\0'),
        uids::CT_IMAGE_STORAGE
    );
    assert_eq!(file.into_inner(), encoded(&instance()));

    let sent = scp.requests();
    assert_eq!(sent.len(), 2, "a C-FIND for the class, then a C-GET");
    assert_eq!(text(&sent[1], tags::QUERY_RETRIEVE_LEVEL), "IMAGE");
    assert_eq!(text(&sent[1], tags::SOP_INSTANCE_UID), INSTANCE);
}

async fn fetch_error(plan: Plan) -> BackendError {
    let scp = Scp::start(plan).await;
    client(&scp)
        .fetch(&key(), &mut Vec::new())
        .await
        .expect_err("fetch fails")
}

#[tokio::test]
async fn an_unknown_instance_is_not_found() {
    let err = fetch_error(Plan::default()).await;
    assert!(
        matches!(err, BackendError::NotFound),
        "no C-FIND match: {err:?}"
    );
    let err = fetch_error(Plan {
        matches: class(),
        get: Get::Final {
            status: 0xC000,
            completed: 0,
            failed: 0,
        },
        ..Plan::default()
    })
    .await;
    assert!(
        matches!(err, BackendError::NotFound),
        "no sub-operation: {err:?}"
    );
}

#[tokio::test]
async fn a_failed_sub_operation_is_an_error() {
    for status in [0xA702, 0xB000] {
        let err = fetch_error(Plan {
            matches: class(),
            get: Get::Final {
                status,
                completed: 0,
                failed: 1,
            },
            ..Plan::default()
        })
        .await;
        assert!(
            matches!(err, BackendError::Unavailable(_)),
            "{status:04X}: {err:?}"
        );
    }
}

#[tokio::test]
async fn an_abort_during_the_retrieve_is_unavailable() {
    let err = fetch_error(Plan {
        matches: class(),
        get: Get::Abort,
        ..Plan::default()
    })
    .await;
    assert!(matches!(err, BackendError::Unavailable(_)), "{err:?}");
}

#[tokio::test]
async fn a_wrong_or_second_instance_is_refused() {
    for (instance, copies) in [("1.2.826.0.1.9", 1), (INSTANCE, 2)] {
        let err = fetch_error(Plan {
            matches: class(),
            get: Get::Send {
                data_set: self::instance(),
                instance: instance.into(),
                copies,
                status: 0,
            },
            ..Plan::default()
        })
        .await;
        assert!(
            matches!(err, BackendError::Protocol(_)),
            "{instance} x{copies}: {err:?}"
        );
    }
}

fn sent(data_set: InMemDicomObject) -> Get {
    Get::Send {
        data_set,
        instance: INSTANCE.into(),
        copies: 1,
        status: 0,
    }
}

fn listed(class: &str, instance: &str) -> InMemDicomObject {
    InMemDicomObject::from_element_iter([
        el(tags::SOP_CLASS_UID, VR::UI, class),
        el(tags::SOP_INSTANCE_UID, VR::UI, instance),
    ])
}

#[tokio::test]
async fn a_listed_instance_is_fetched_without_a_class_query() {
    let scp = Scp::start(Plan {
        matches: class(),
        get: sent(instance()),
        ..Plan::default()
    })
    .await;
    let dimse = client(&scp);
    dimse
        .instances(&uid(STUDY), &uid(SERIES))
        .await
        .expect("listing");
    let mut out = Vec::new();
    dimse.fetch(&key(), &mut out).await.expect("fetch");
    assert_eq!(&out[128..132], b"DICM");
    let sent = scp.requests();
    assert_eq!(sent.len(), 2, "the listing, then a C-GET");
    assert!(sent[1].get(tags::SOP_CLASS_UID).is_none(), "a C-GET");
}

#[tokio::test]
async fn a_stored_instance_is_fetched_without_a_class_query() {
    let scp = Scp::start(Plan {
        get: sent(instance()),
        ..Plan::default()
    })
    .await;
    let dimse = client(&scp);
    let (f, item) = upload(&entries::EXPLICIT_VR_LITTLE_ENDIAN.erased(), 100);
    dimse.store(&mut &f[..], &item).await.expect("store");
    dimse.fetch(&key(), &mut Vec::new()).await.expect("fetch");
    assert_eq!(scp.requests().len(), 1, "only the C-GET");
}

/// The listing names the wrong class for the instance; the class query that follows the
/// failed C-GET gets the first match, which names the right one.
#[tokio::test]
async fn a_wrong_listed_class_falls_back_to_the_class_query() {
    let scp = Scp::start(Plan {
        matches: vec![
            listed(uids::CT_IMAGE_STORAGE, "1.2.826.0.1.1.2.9"),
            listed(uids::MR_IMAGE_STORAGE, INSTANCE),
        ],
        get: sent(instance()),
        ..Plan::default()
    })
    .await;
    let dimse = client(&scp);
    dimse
        .instances(&uid(STUDY), &uid(SERIES))
        .await
        .expect("listing");
    let mut out = Vec::new();
    let n = dimse.fetch(&key(), &mut out).await.expect("fetch");
    assert_eq!(n, out.len() as u64);
    let file = dicom_object::OpenFileOptions::new()
        .from_reader(&out[128..])
        .expect("one Part 10 file");
    assert_eq!(file.into_inner(), encoded(&instance()));
    assert_eq!(
        scp.requests().len(),
        4,
        "listing, failed C-GET, class query, C-GET"
    );
    dimse.fetch(&key(), &mut Vec::new()).await.expect("fetch");
    assert_eq!(scp.requests().len(), 5, "the queried class is remembered");
}

#[tokio::test]
async fn a_retrieve_that_wrote_data_is_not_repeated() {
    let scp = Scp::start(Plan {
        matches: class(),
        get: Get::Send {
            data_set: instance(),
            instance: INSTANCE.into(),
            copies: 2,
            status: 0,
        },
        ..Plan::default()
    })
    .await;
    let dimse = client(&scp);
    dimse
        .instances(&uid(STUDY), &uid(SERIES))
        .await
        .expect("listing");
    let err = dimse
        .fetch(&key(), &mut Vec::new())
        .await
        .expect_err("a second instance");
    assert!(matches!(err, BackendError::Protocol(_)), "{err:?}");
    assert_eq!(scp.requests().len(), 2, "the listing and one C-GET");
}

/// A Part 10 file of [`instance`] with `pixels` bytes of pixel data in `ts`, and its item.
fn upload(ts: &TransferSyntax, pixels: usize) -> (Vec<u8>, Item) {
    let mut o = instance();
    o.put(el(tags::PIXEL_DATA, VR::OW, vec![7_u8; pixels]));
    o.put(el(tags::PATIENT_ID, VR::LO, "P1"));
    let meta = FileMetaTableBuilder::new()
        .media_storage_sop_class_uid(uids::CT_IMAGE_STORAGE)
        .media_storage_sop_instance_uid(INSTANCE)
        .transfer_syntax(ts.uid())
        .implementation_class_uid("2.25.1")
        .build()
        .expect("meta group");
    let mut f = vec![0; 128];
    f.extend_from_slice(b"DICM");
    meta.write(&mut f).expect("meta group");
    o.write_dataset_with_ts(&mut f, ts).expect("data set");
    let item = validate(std::io::Cursor::new(&f), u64::MAX).expect("a valid file");
    (f, item)
}

async fn store(plan: Plan, f: &[u8], item: &Item) -> (Result<Receipt, UploadError>, Scp) {
    let scp = Scp::start(plan).await;
    let r = client(&scp).store(&mut &f[..], item).await;
    (r, scp)
}

#[tokio::test]
async fn a_store_sends_the_data_set_as_it_is_in_fragments_that_fit() {
    let ts = entries::EXPLICIT_VR_LITTLE_ENDIAN.erased();
    for (max_pdu, largest) in [(4096, 4090), (1 << 20, (128 << 10) - 6)] {
        let (f, item) = upload(&ts, 300_000);
        let plan = Plan {
            max_pdu,
            ..Plan::default()
        };
        let (r, scp) = store(plan, &f, &item).await;
        assert_eq!(r.expect("stored"), Receipt::default());
        let stores = scp.stores();
        assert_eq!(stores.len(), 1);
        let s = &stores[0];
        assert!(s.data[..] == f[usize::try_from(item.data_offset).expect("small")..]);
        assert_eq!(s.syntax, uids::EXPLICIT_VR_LITTLE_ENDIAN);
        assert_eq!(
            text(&s.command, tags::AFFECTED_SOP_CLASS_UID),
            uids::CT_IMAGE_STORAGE
        );
        assert_eq!(text(&s.command, tags::AFFECTED_SOP_INSTANCE_UID), INSTANCE);
        assert_eq!(s.fragments.iter().max(), Some(&largest), "{max_pdu}");
    }
}

#[tokio::test]
async fn the_store_status_decides_the_outcome() {
    let (f, item) = upload(&entries::EXPLICIT_VR_LITTLE_ENDIAN.erased(), 10);
    let plan = |s| Plan {
        store: Store::Status(s),
        ..Plan::default()
    };
    let (r, _) = store(plan(0xB007), &f, &item).await;
    assert_eq!(
        r.expect("stored with a warning").warnings,
        ["warning status B007"]
    );
    for (status, want) in [
        (0x0111, "Exists"),
        (0xA700, "Unavailable"),
        (0xA7FF, "Unavailable"),
        (0xC000, "Refused"),
        (0xA900, "Refused"),
        (0xFE00, "Refused"),
        (0xFF00, "Refused"),
    ] {
        let (r, _) = store(plan(status), &f, &item).await;
        let got = format!("{:?}", r.expect_err("fails"));
        assert!(got.starts_with(want), "{status:04X}: {got}");
    }
}

#[tokio::test]
async fn a_syntax_the_server_does_not_accept_is_refused() {
    let (f, item) = upload(&entries::IMPLICIT_VR_LITTLE_ENDIAN.erased(), 10);
    let (r, scp) = store(Plan::default(), &f, &item).await;
    assert!(matches!(r, Err(UploadError::Refused(_))), "{r:?}");
    assert!(scp.stores().is_empty());
}

#[tokio::test]
async fn an_abort_during_a_store_is_unavailable() {
    let (f, item) = upload(&entries::EXPLICIT_VR_LITTLE_ENDIAN.erased(), 10);
    let plan = Plan {
        store: Store::Abort,
        ..Plan::default()
    };
    let (r, _) = store(plan, &f, &item).await;
    assert!(matches!(r, Err(UploadError::Unavailable(_))), "{r:?}");
}

#[tokio::test]
async fn a_file_shorter_than_validated_fails_without_a_response() {
    let (f, item) = upload(&entries::EXPLICIT_VR_LITTLE_ENDIAN.erased(), 10);
    let (r, scp) = store(Plan::default(), &f[..f.len() - 1], &item).await;
    assert!(matches!(r, Err(UploadError::Io(_))), "{r:?}");
    assert!(scp.stores().is_empty());
}

#[tokio::test]
async fn a_silent_server_times_out_a_store() {
    let (f, item) = upload(&entries::EXPLICIT_VR_LITTLE_ENDIAN.erased(), 10);
    let scp = Scp::start(Plan {
        silent: true,
        ..Plan::default()
    })
    .await;
    let b = backend(&scp, AE_TITLE, Duration::from_millis(300), 1 << 20);
    let r = b.store(&mut &f[..], &item).await;
    assert!(matches!(r, Err(UploadError::Timeout)), "{r:?}");
}

#[tokio::test]
async fn a_store_answered_by_another_message_is_a_protocol_error() {
    let (f, item) = upload(&entries::EXPLICIT_VR_LITTLE_ENDIAN.erased(), 10);
    for field in [0x8020, 0x8010, 0x0001] {
        let plan = Plan {
            store: Store::Field(field),
            ..Plan::default()
        };
        let (r, _) = store(plan, &f, &item).await;
        assert!(
            matches!(r, Err(UploadError::Protocol(_))),
            "{field:04X}: {r:?}"
        );
    }
}

fn message_id(o: &InMemDicomObject) -> u16 {
    o.get(tags::MESSAGE_ID)
        .and_then(|e| e.to_int::<u16>().ok())
        .expect("message ID")
}

#[tokio::test]
async fn consecutive_stores_share_an_association_with_new_message_ids() {
    let scp = Scp::start(Plan::default()).await;
    let dimse = client(&scp);
    let (f, item) = upload(&entries::EXPLICIT_VR_LITTLE_ENDIAN.erased(), 10);
    for _ in 0..3 {
        dimse.store(&mut &f[..], &item).await.expect("stored");
    }
    assert_eq!(scp.associations(), (1, 0));
    let ids: Vec<_> = scp
        .stores()
        .iter()
        .map(|s| message_id(&s.command))
        .collect();
    assert_eq!(ids, [1, 2, 3]);
}

#[tokio::test]
async fn consecutive_listings_and_retrieves_share_associations() {
    let scp = Scp::start(Plan {
        matches: class(),
        get: sent(instance()),
        ..Plan::default()
    })
    .await;
    let dimse = client(&scp);
    for _ in 0..3 {
        dimse
            .instances(&uid(STUDY), &uid(SERIES))
            .await
            .expect("listing");
        dimse.fetch(&key(), &mut Vec::new()).await.expect("fetch");
    }
    assert_eq!(
        scp.associations(),
        (2, 0),
        "one C-FIND and one C-GET association"
    );
    assert_eq!(scp.requests().len(), 6);
}

#[tokio::test]
async fn an_idle_association_is_released() {
    let scp = Scp::start(Plan::default()).await;
    let dimse = keeping(&scp, Duration::from_millis(200));
    let (f, item) = upload(&entries::EXPLICIT_VR_LITTLE_ENDIAN.erased(), 10);
    dimse.store(&mut &f[..], &item).await.expect("stored");
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(scp.associations(), (1, 1));
    dimse.store(&mut &f[..], &item).await.expect("stored");
    assert_eq!(scp.associations(), (2, 1));
}

#[tokio::test]
async fn a_zero_keep_time_releases_each_association_at_once() {
    let scp = Scp::start(Plan::default()).await;
    let dimse = keeping(&scp, Duration::ZERO);
    let (f, item) = upload(&entries::EXPLICIT_VR_LITTLE_ENDIAN.erased(), 10);
    for _ in 0..2 {
        dimse.store(&mut &f[..], &item).await.expect("stored");
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(scp.associations(), (2, 2));
}

#[tokio::test]
async fn an_association_that_the_server_ended_is_not_reused() {
    let (f, item) = upload(&entries::EXPLICIT_VR_LITTLE_ENDIAN.erased(), 10);
    for then in [Then::Release, Then::Close, Then::AbortWithAnswer] {
        let scp = Scp::start(Plan {
            then,
            ..Plan::default()
        })
        .await;
        let dimse = client(&scp);
        for _ in 0..2 {
            dimse.store(&mut &f[..], &item).await.expect("stored");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(scp.associations().0, 2, "{then:?}");
        assert_eq!(scp.stores().len(), 2, "{then:?}");
    }
}

#[tokio::test]
async fn a_listing_cut_at_its_limit_ends_its_association() {
    let scp = Scp::start(Plan {
        matches: (1..=5).map(|n| study(n, "P1")).collect(),
        ..Plan::default()
    })
    .await;
    let dimse = client(&scp);
    for _ in 0..2 {
        let listing = dimse.studies(&StudyQuery::all(2)).await.expect("studies");
        assert!(listing.truncated);
    }
    assert_eq!(scp.associations().0, 2);
}

#[tokio::test]
async fn reads_that_fail_on_a_kept_association_run_again_on_a_new_one() {
    let scp = Scp::start(Plan {
        matches: class(),
        get: sent(instance()),
        then: Then::AbortNext,
        ..Plan::default()
    })
    .await;
    let dimse = client(&scp);
    for _ in 0..2 {
        dimse
            .instances(&uid(STUDY), &uid(SERIES))
            .await
            .expect("listing");
        let mut out = Vec::new();
        dimse.fetch(&key(), &mut out).await.expect("fetch");
        assert_eq!(&out[128..132], b"DICM");
    }
    assert_eq!(scp.associations().0, 4);
    assert_eq!(scp.requests().len(), 4);
}

#[tokio::test]
async fn a_store_that_fails_on_a_kept_association_is_not_sent_again() {
    let scp = Scp::start(Plan {
        then: Then::AbortNext,
        ..Plan::default()
    })
    .await;
    let dimse = client(&scp);
    let (f, item) = upload(&entries::EXPLICIT_VR_LITTLE_ENDIAN.erased(), 10);
    dimse.store(&mut &f[..], &item).await.expect("stored");
    let r = dimse.store(&mut &f[..], &item).await;
    assert!(matches!(r, Err(UploadError::Unavailable(_))), "{r:?}");
    assert_eq!(scp.associations().0, 1);
    assert_eq!(scp.stores().len(), 1);
}
