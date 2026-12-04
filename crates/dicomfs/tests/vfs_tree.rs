use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use dicomfs::domain::{PatientKey, Uid};
use dicomfs::testkit::{Archive, FakeBackend, Op, fixture};
use dicomfs::vfs::{
    Anchor, Content, Entry, Kind, Node, Options, TRUNCATED, Tree, naming,
    yaml::{Bulk, Yaml},
};
use jiff::{
    Timestamp,
    tz::{Offset, TimeZone},
};

fn mounted() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
}

fn tree_with(limit: usize, tz: TimeZone) -> (Arc<FakeBackend>, Tree) {
    tree_full(limit, tz, None)
}

fn tree_full(limit: usize, tz: TimeZone, yaml: Option<Yaml>) -> (Arc<FakeBackend>, Tree) {
    let fake = Arc::new(FakeBackend::new(Archive::standard()));
    let opts = Options {
        limit,
        years: 2023..=2024,
        tz,
        mounted: mounted(),
        yaml,
    };
    (fake.clone(), Tree::new(fake, opts))
}

fn tree_yaml() -> (Arc<FakeBackend>, Tree) {
    let yaml = Yaml {
        bulk: Bulk::Summary,
        inline: 0,
    };
    tree_full(100, TimeZone::UTC, Some(yaml))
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
    assert_eq!(names(&root), ["dates", "patients", "query", "studies"]);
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
    let key = dicomfs::domain::InstanceKey {
        study: uid("2.25.1000.1"),
        series: uid("2.25.1000.1.2"),
        instance: uid("2.25.1000.1.2.1"),
    };
    let anchor = Anchor::Patient(PatientKey {
        id: "P001".into(),
        issuer: None,
    });
    assert_eq!(report.node, Node::Instance(anchor, key.clone()));
    assert_eq!(t.file(&report.node), Some(Content::Instance(key)));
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

    let before = fake.calls(dicomfs::testkit::Op::Studies);
    for bad in ["2.25.999", "../x", "", "2.25.1000.1 ", "2.25.1000.1\0"] {
        assert_eq!(
            t.lookup(&Node::Studies, bad).await.expect("backend"),
            None,
            "{bad:?}"
        );
    }
    assert_eq!(fake.calls(dicomfs::testkit::Op::Studies), before + 1);
}

#[tokio::test]
async fn truncated_listings_show_an_empty_marker() {
    let (_, t) = tree_with(1, TimeZone::UTC);
    let patients = t.children(&Node::Patients).await.expect("backend");
    assert_eq!(patients.len(), 2);
    let marker = resolve(&t, &["patients", TRUNCATED]).await;
    assert_eq!(marker.node, Node::Truncated(Box::new(Node::Patients)));
    assert_eq!((marker.attr.kind, marker.attr.size), (Kind::File, Some(0)));
    assert_eq!(t.file(&marker.node), Some(Content::Empty));
    assert_eq!(t.parent(&marker.node), Some(Node::Patients));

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
    for (yaml, (_, t)) in [(false, tree()), (true, tree_yaml())] {
        let mut pending = vec![Node::Root, Node::Filter("Modality=CT".into())];
        let (mut seen, mut described) = (0, 0);
        while let Some(dir) = pending.pop() {
            for e in t.children(&dir).await.expect("backend") {
                assert_eq!(t.parent(&e.node), Some(dir.clone()), "{}", e.name);
                assert_eq!(
                    t.lookup(&dir, &e.name).await.expect("backend"),
                    Some(e.clone())
                );
                assert_eq!(t.attr(&e.node).await.expect("backend"), Some(e.attr));
                assert_eq!(t.file(&e.node).is_some(), e.attr.kind == Kind::File);
                if e.attr.kind == Kind::Dir {
                    pending.push(e.node);
                } else if matches!(e.node, Node::Yaml(_)) {
                    described += 1;
                }
                seen += 1;
            }
        }
        let instances = 9;
        assert!(seen > 3 * instances, "walked only {seen} entries");
        assert_eq!(described > 0, yaml, "{described} YAML files");
    }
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

async fn read(t: &Tree, e: &Entry) -> String {
    let mut out = Vec::new();
    let c = t.file(&e.node).expect("a file");
    let n = t.content(&c, &mut out).await.expect("backend");
    assert_eq!(n, out.len() as u64);
    String::from_utf8(out).expect("UTF-8")
}

fn parse(text: &str) -> serde_norway::Value {
    serde_norway::from_str(text).expect("YAML")
}

#[tokio::test]
async fn yaml_files_describe_their_study_series_and_instances() {
    let (_, t) = tree_yaml();
    let study = resolve(&t, &["studies", "2.25.1000.1"]).await;
    let entries = t.children(&study.node).await.expect("backend");
    assert_eq!(
        names(&entries),
        ["2.25.1000.1.1", "2.25.1000.1.2", "study.yaml"]
    );
    let doc = parse(&read(&t, &entries[2]).await);
    assert_eq!(doc["StudyInstanceUID"], "2.25.1000.1");
    assert_eq!(doc["StudyDescription"], "CHEST CT");
    assert_eq!(doc["series"][1]["Modality"], "SR");
    assert_eq!(entries[2].attr.time, study.attr.time);

    let series = resolve(&t, &["studies", "2.25.1000.1", "2.25.1000.1.1"]).await;
    let files = t.children(&series.node).await.expect("backend");
    let mut expected: Vec<String> = (1..=3)
        .flat_map(|i| ["dcm", "yaml"].map(|x| format!("2.25.1000.1.1.{i}.{x}")))
        .collect();
    expected.push("series.yaml".into());
    assert_eq!(names(&files), expected);
    let doc = parse(&read(&t, &files[6]).await);
    assert_eq!(doc["SeriesInstanceUID"], "2.25.1000.1.1");
    assert_eq!(doc["instances"][2]["SOPInstanceUID"], "2.25.1000.1.1.3");
    assert_eq!(doc["instances"][2]["InstanceNumber"], 3);

    let (dcm, yaml) = (&files[2], &files[3]);
    assert_eq!(yaml.attr.time, dcm.attr.time);
    let text = read(&t, yaml).await;
    assert!(text.starts_with("# dicomfs yaml v1 (lossy). SOPInstanceUID: 2.25.1000.1.1.2\n"));
    let doc = parse(&text);
    assert_eq!(doc["SOPInstanceUID"], "2.25.1000.1.1.2");
    assert_eq!(doc["PatientName"], "DOE^JOHN");
    assert_eq!(doc["PixelData"]["length"], 32);
    assert!(doc["PixelData"].get("data").is_none(), "summary mode");
}

#[tokio::test]
async fn descriptive_names_keep_their_stem_for_yaml() {
    let (_, t) = tree_yaml();
    let chest = study_name("20240301", "CHEST_CT", 1);
    let sr = series_name("SR_NA", "2.25.1000.1.2");
    let dir = resolve(&t, &["patients", &john(), &chest, &sr]).await;
    let files = t.children(&dir.node).await.expect("backend");
    assert_eq!(
        names(&files),
        [
            "00000_2.25.1000.1.2.1.dcm",
            "00000_2.25.1000.1.2.1.yaml",
            "series.yaml"
        ]
    );
}

#[tokio::test]
async fn yaml_of_a_vanished_series_is_not_found() {
    let (fake, t) = tree_yaml();
    let series = resolve(&t, &["studies", "2.25.1000.1", "2.25.1000.1.2"]).await;
    let e = t
        .lookup(&series.node, "series.yaml")
        .await
        .expect("backend")
        .expect("listed");
    fake.update(|a| {
        for k in a.keys() {
            if k.series.as_str() == "2.25.1000.1.2" {
                a.remove(&k);
            }
        }
    });
    let c = t.file(&e.node).expect("a file");
    let err = t.content(&c, &mut Vec::new()).await.expect_err("gone");
    assert!(
        matches!(err, dicomfs::domain::BackendError::NotFound),
        "{err}"
    );
}

#[tokio::test]
async fn yaml_content_is_absent_while_the_view_is_off() {
    let (fake, t) = tree();
    let k = Archive::standard().keys()[0].clone();
    for c in [
        Content::InstanceYaml(k.clone()),
        Content::StudyYaml(k.study.clone()),
        Content::SeriesYaml(k.study.clone(), k.series.clone()),
    ] {
        let err = t.content(&c, &mut Vec::new()).await.expect_err("off");
        assert!(
            matches!(err, dicomfs::domain::BackendError::NotFound),
            "{err}"
        );
    }
    for op in [Op::Fetch, Op::Studies, Op::Series, Op::Instances] {
        assert_eq!(fake.calls(op), 0, "{op:?}");
    }
}

#[tokio::test]
async fn query_names_select_studies_down_to_instances() {
    let (_, t) = tree();
    assert_eq!(t.children(&Node::Query).await.expect("backend"), []);
    let select = async |name: &str| {
        let dir = resolve(&t, &["query", name]).await;
        assert_eq!(dir.node, Node::Filter(name.into()));
        assert_eq!(dir.attr.kind, Kind::Dir);
        names(&t.children(&dir.node).await.expect("backend"))
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    };
    let chest = study_name("20240301", "CHEST_CT", 1);
    let brain = study_name("20240415", "BRAIN_MR", 2);
    let abdomen = study_name("20230610", "ABDOMEN_CT", 3);
    assert_eq!(
        select("Modality=CT").await,
        [abdomen.clone(), chest.clone()]
    );
    assert_eq!(select("Modality=SR").await, std::slice::from_ref(&chest));
    assert_eq!(select("PatientName=DOE^J*").await.len(), 3);
    assert_eq!(
        select("PatientName=doe^jo?n").await,
        [chest.clone(), brain.clone()]
    );
    assert_eq!(
        select("AccessionNumber=ACC2").await,
        std::slice::from_ref(&brain)
    );
    assert_eq!(select("StudyDescription=*CT").await.len(), 2);
    assert_eq!(
        select("StudyDate=20240101-20241231,PatientID=P001").await,
        [chest.clone(), brain]
    );
    assert_eq!(
        select("PatientID=P001,Modality=US").await,
        Vec::<String>::new()
    );

    let ct = series_name("CT_2_AXIAL", "2.25.1000.1.1");
    let file = resolve(
        &t,
        &[
            "query",
            "Modality=CT",
            &chest,
            &ct,
            "00001_2.25.1000.1.1.1.dcm",
        ],
    )
    .await;
    let anchor = Anchor::Query("Modality=CT".into());
    assert!(matches!(&file.node, Node::Instance(a, _) if *a == anchor));
}

#[tokio::test]
async fn invalid_query_names_are_absent_without_a_server_call() {
    let (fake, t) = tree();
    let calls = || [Op::Patients, Op::Studies, Op::Series, Op::Instances].map(|o| fake.calls(o));
    let before = calls();
    for bad in [
        "CT",
        "Modality",
        "Bogus=1",
        "Modality=",
        "StudyDate=2024",
        TRUNCATED,
    ] {
        assert_eq!(
            t.lookup(&Node::Query, bad).await.expect("backend"),
            None,
            "{bad}"
        );
        let node = Node::Filter(bad.into());
        assert_eq!(t.attr(&node).await.expect("backend"), None, "{bad}");
        assert_eq!(t.children(&node).await.expect("backend"), [], "{bad}");
    }
    assert_eq!(calls(), before);
}

#[tokio::test]
async fn a_query_listing_stops_at_the_limit() {
    let (_, t) = tree_with(1, TimeZone::UTC);
    let dir = resolve(&t, &["query", "Modality=CT"]).await;
    let listing = t.children(&dir.node).await.expect("backend");
    assert_eq!(listing.len(), 2);
    assert_eq!(listing[1].name, TRUNCATED);
    let marker = resolve(&t, &["query", "Modality=CT", TRUNCATED]).await;
    assert_eq!(t.parent(&marker.node), Some(dir.node));
}
