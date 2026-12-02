use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use dicomfs_core::{PatientKey, Uid};
use dicomfs_testkit::{Archive, FakeBackend, fixture};
use dicomfs_vfs::{Anchor, Content, Entry, Kind, Node, Options, TRUNCATED, Tree, naming};
use jiff::{
    Timestamp,
    tz::{Offset, TimeZone},
};

fn mounted() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
}

fn tree_with(limit: usize, tz: TimeZone) -> (Arc<FakeBackend>, Tree) {
    let fake = Arc::new(FakeBackend::new(Archive::standard()));
    let opts = Options {
        limit,
        years: 2023..=2024,
        tz,
        mounted: mounted(),
    };
    (fake.clone(), Tree::new(fake, opts))
}

fn tree() -> (Arc<FakeBackend>, Tree) {
    tree_with(100, TimeZone::UTC)
}

fn ts(s: &str) -> SystemTime {
    let t: Timestamp = s.parse().expect("valid timestamp");
    SystemTime::try_from(t).expect("representable")
}

fn uid(s: &str) -> Uid {
    Uid::parse(s).expect("valid UID")
}

fn names(entries: &[Entry]) -> Vec<&str> {
    entries.iter().map(|e| e.name.as_str()).collect()
}

async fn resolve(t: &Tree, path: &[&str]) -> Entry {
    let mut dir = Node::Root;
    let mut found = None;
    for name in path {
        let e = t
            .lookup(&dir, name)
            .await
            .expect("backend")
            .unwrap_or_else(|| panic!("{name} missing"));
        dir = e.node.clone();
        found = Some(e);
    }
    found.expect("non-empty path")
}

fn john() -> String {
    format!("DOE_JOHN_P001_{}", naming::tag(&["P001", ""]))
}

fn study_name(date: &str, desc: &str, n: u32) -> String {
    format!("{date}_{desc}_{}", naming::tag(&[&fixture::study_uid(n)]))
}

fn series_name(head: &str, uid: &str) -> String {
    format!("{head}_{}", naming::tag(&[uid]))
}

#[tokio::test]
async fn root_lists_the_views() {
    let (_, t) = tree();
    let root = t.children(&Node::Root).await.expect("backend");
    assert_eq!(names(&root), ["dates", "patients", "studies"]);
    assert!(
        root.iter()
            .all(|e| e.attr.kind == Kind::Dir && e.attr.time == mounted())
    );
}

#[tokio::test]
async fn patients_have_safe_and_distinct_names() {
    let (_, t) = tree();
    let patients = t.children(&Node::Patients).await.expect("backend");
    let expected = [
        format!("DOE_JANE_P001_{}", naming::tag(&["P001", "OTHER"])),
        john(),
        format!("O_BRIEN_PAT_P002_{}", naming::tag(&["P002", "HOSP"])),
        format!("山田_太郎_P003_{}", naming::tag(&["P003", ""])),
    ];
    assert_eq!(names(&patients), expected);
    let key = PatientKey {
        id: "P001".into(),
        issuer: Some("OTHER".into()),
    };
    assert_eq!(patients[0].node, Node::Patient(key));
}

#[tokio::test]
async fn patient_view_reaches_instances() {
    let (_, t) = tree();
    let john = john();
    let studies = t
        .children(&resolve(&t, &["patients", &john]).await.node)
        .await
        .expect("backend");
    assert_eq!(
        names(&studies),
        [
            study_name("20240301", "CHEST_CT", 1),
            study_name("20240415", "BRAIN_MR", 2)
        ]
    );

    let chest = study_name("20240301", "CHEST_CT", 1);
    let series = t
        .children(&resolve(&t, &["patients", &john, &chest]).await.node)
        .await
        .expect("backend");
    let ct = series_name("CT_2_AXIAL", "2.25.1000.1.1");
    let sr = series_name("SR_NA", "2.25.1000.1.2");
    assert_eq!(names(&series), [ct.clone(), sr.clone()]);

    let ct_dir = resolve(&t, &["patients", &john, &chest, &ct]).await;
    let files = t.children(&ct_dir.node).await.expect("backend");
    let expected: Vec<String> = (1..=3)
        .map(|i| format!("{i:05}_2.25.1000.1.1.{i}.dcm"))
        .collect();
    assert_eq!(names(&files), expected);
    assert!(
        files
            .iter()
            .all(|f| f.attr.kind == Kind::File && f.attr.size.is_none())
    );

    let report = resolve(
        &t,
        &["patients", &john, &chest, &sr, "00000_2.25.1000.1.2.1.dcm"],
    )
    .await;
    let key = dicomfs_core::InstanceKey {
        study: uid("2.25.1000.1"),
        series: uid("2.25.1000.1.2"),
        instance: uid("2.25.1000.1.2.1"),
    };
    let anchor = Anchor::Patient(PatientKey {
        id: "P001".into(),
        issuer: None,
    });
    assert_eq!(report.node, Node::Instance(anchor, key.clone()));
    assert_eq!(report.node.content(), Some(Content::Instance(key)));
}

#[tokio::test]
async fn hostile_values_stay_inside_their_directory() {
    let (_, t) = tree();
    let obrien = format!("O_BRIEN_PAT_P002_{}", naming::tag(&["P002", "HOSP"]));
    let studies = t
        .children(&resolve(&t, &["patients", &obrien]).await.node)
        .await
        .expect("backend");
    assert_eq!(names(&studies), [study_name("2023", ".._.._etc", 4)]);
    assert!(
        studies
            .iter()
            .all(|e| !e.name.contains('/') && !e.name.starts_with('.'))
    );
}

#[tokio::test]
async fn studies_view_uses_uids_beyond_the_limit() {
    let (fake, t) = tree_with(2, TimeZone::UTC);
    let listing = t.children(&Node::Studies).await.expect("backend");
    assert_eq!(names(&listing), ["2.25.1000.1", "2.25.1000.2", TRUNCATED]);

    let fifth = resolve(&t, &["studies", "2.25.1000.5"]).await;
    assert_eq!(fifth.node, Node::Study(Anchor::Uid, uid("2.25.1000.5")));
    let series = t.children(&fifth.node).await.expect("backend");
    assert_eq!(names(&series), ["2.25.1000.5.1"]);
    let files = t.children(&series[0].node).await.expect("backend");
    assert_eq!(names(&files), ["2.25.1000.5.1.1.dcm"]);

    let before = fake.calls(dicomfs_testkit::Op::Studies);
    for bad in ["2.25.999", "../x", "", "2.25.1000.1 ", "2.25.1000.1\0"] {
        assert_eq!(
            t.lookup(&Node::Studies, bad).await.expect("backend"),
            None,
            "{bad:?}"
        );
    }
    assert_eq!(fake.calls(dicomfs_testkit::Op::Studies), before + 1);
}

#[tokio::test]
async fn truncated_listings_show_an_empty_marker() {
    let (_, t) = tree_with(1, TimeZone::UTC);
    let patients = t.children(&Node::Patients).await.expect("backend");
    assert_eq!(patients.len(), 2);
    let marker = resolve(&t, &["patients", TRUNCATED]).await;
    assert_eq!(marker.node, Node::Truncated(Box::new(Node::Patients)));
    assert_eq!((marker.attr.kind, marker.attr.size), (Kind::File, Some(0)));
    assert_eq!(marker.node.content(), Some(Content::Empty));
    assert_eq!(marker.node.parent(), Some(Node::Patients));

    let (_, full) = tree();
    let all = full.children(&Node::Patients).await.expect("backend");
    assert!(!names(&all).contains(&TRUNCATED));
}

#[tokio::test]
async fn dates_list_only_days_with_complete_dates() {
    let (_, t) = tree();
    assert_eq!(
        names(&t.children(&Node::Dates).await.expect("backend")),
        ["2023", "2024"]
    );
    let months = t.children(&Node::Year(2024)).await.expect("backend");
    let expected: Vec<String> = (1..=12).map(|m| format!("{m:02}")).collect();
    assert_eq!(names(&months), expected);

    assert_eq!(
        names(&t.children(&Node::Month(2024, 3)).await.expect("backend")),
        ["01"]
    );
    assert_eq!(
        names(&t.children(&Node::Month(2023, 6)).await.expect("backend")),
        ["10"]
    );
    assert_eq!(
        t.children(&Node::Month(2023, 1)).await.expect("backend"),
        []
    );

    let day = resolve(&t, &["dates", "2024", "03", "01"]).await;
    let studies = t.children(&day.node).await.expect("backend");
    assert_eq!(names(&studies), [study_name("20240301", "CHEST_CT", 1)]);
    assert!(matches!(&studies[0].node, Node::Study(Anchor::Day(_), _)));
}

#[tokio::test]
async fn timestamps_follow_the_most_specific_source() {
    let (_, t) = tree();
    let john = john();
    let chest = study_name("20240301", "CHEST_CT", 1);
    let ct = series_name("CT_2_AXIAL", "2.25.1000.1.1");
    let sr = series_name("SR_NA", "2.25.1000.1.2");
    let time = async |path: &[&str]| resolve(&t, path).await.attr.time;

    assert_eq!(time(&["patients", &john]).await, ts("2024-04-15T09:00:00Z"));
    assert_eq!(
        time(&["patients", &john, &chest]).await,
        ts("2024-03-01T10:15:00Z")
    );
    assert_eq!(
        time(&["patients", &john, &chest, &ct]).await,
        ts("2024-03-01T10:15:00Z")
    );
    assert_eq!(
        time(&["patients", &john, &chest, &sr]).await,
        ts("2024-03-01T10:15:00Z")
    );
    let acquired = time(&["patients", &john, &chest, &ct, "00002_2.25.1000.1.1.2.dcm"]).await;
    assert_eq!(acquired, ts("2024-03-01T10:21:02Z"));
    let content = time(&["patients", &john, &chest, &sr, "00000_2.25.1000.1.2.1.dcm"]).await;
    assert_eq!(content, ts("2024-03-02T08:00:00Z"));
    let fallback = time(&[
        "studies",
        "2.25.1000.2",
        "2.25.1000.2.1",
        "2.25.1000.2.1.1.dcm",
    ])
    .await;
    assert_eq!(fallback, ts("2024-04-15T09:00:00Z"));

    assert_eq!(
        time(&["studies", "2.25.1000.4"]).await,
        ts("2022-12-31T23:00:00Z")
    );
    let us = time(&[
        "studies",
        "2.25.1000.4",
        "2.25.1000.4.1",
        "2.25.1000.4.1.1.dcm",
    ])
    .await;
    assert_eq!(us, ts("2023-01-02T02:04:05.123Z"));
    assert_eq!(
        time(&["studies", "2.25.1000.5"]).await,
        ts("1965-07-20T08:00:00Z")
    );
    assert_eq!(
        time(&["dates", "2024", "03"]).await,
        ts("2024-03-01T00:00:00Z")
    );
}

#[tokio::test]
async fn default_zone_applies_only_without_an_offset() {
    let (_, t) = tree_with(100, TimeZone::fixed(Offset::constant(2)));
    let at = async |path: &[&str]| resolve(&t, path).await.attr.time;
    assert_eq!(
        at(&["studies", "2.25.1000.1"]).await,
        ts("2024-03-01T08:15:00Z")
    );
    assert_eq!(
        at(&["studies", "2.25.1000.4"]).await,
        ts("2022-12-31T23:00:00Z")
    );
    assert_eq!(at(&["dates", "2024"]).await, ts("2023-12-31T22:00:00Z"));
}

#[tokio::test]
async fn every_entry_resolves_to_itself() {
    let (_, t) = tree();
    let mut pending = vec![Node::Root];
    let mut seen = 0;
    while let Some(dir) = pending.pop() {
        for e in t.children(&dir).await.expect("backend") {
            assert_eq!(e.node.parent(), Some(dir.clone()), "{}", e.name);
            assert_eq!(
                t.lookup(&dir, &e.name).await.expect("backend"),
                Some(e.clone())
            );
            assert_eq!(t.attr(&e.node).await.expect("backend"), Some(e.attr));
            assert_eq!(e.node.content().is_some(), e.attr.kind == Kind::File);
            if e.attr.kind == Kind::Dir {
                pending.push(e.node);
            }
            seen += 1;
        }
    }
    let instances = 9;
    assert!(seen > 3 * instances, "walked only {seen} entries");
}

#[tokio::test]
async fn unknown_and_vanished_nodes_are_absent() {
    let (fake, t) = tree();
    assert_eq!(
        t.lookup(&Node::Patients, "NOBODY").await.expect("backend"),
        None
    );
    assert_eq!(
        t.lookup(&Node::Root, "upload").await.expect("backend"),
        None
    );

    let study = resolve(&t, &["studies", "2.25.1000.1"]).await.node;
    let file = resolve(
        &t,
        &[
            "studies",
            "2.25.1000.1",
            "2.25.1000.1.1",
            "2.25.1000.1.1.1.dcm",
        ],
    )
    .await
    .node;
    assert_eq!(t.children(&file).await.expect("backend"), []);

    fake.update(|a| *a = Archive::default());
    assert_eq!(t.attr(&study).await.expect("backend"), None);
    assert_eq!(t.attr(&file).await.expect("backend"), None);
    assert_eq!(t.children(&study).await.expect("backend"), []);
    assert_eq!(t.children(&Node::Patients).await.expect("backend"), []);
}
