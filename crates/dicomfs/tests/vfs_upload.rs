//! The `upload/` namespace through the tree: only its entries change.

use std::{
    collections::HashSet,
    mem::{Discriminant, discriminant},
    sync::Arc,
    time::SystemTime,
};

use dicomfs::testkit::{Archive, FakeBackend, Op};
use dicomfs::vfs::{
    Kind, Node, Options, Tree,
    upload::{Error, Id},
    yaml::{Bulk, Yaml},
};
use jiff::tz::TimeZone;

const UPLOAD: Node = Node::Upload(Id::ROOT);

fn tree(limit: usize, upload: bool) -> (Arc<FakeBackend>, Tree) {
    let fake = Arc::new(FakeBackend::new(Archive::standard()));
    let opts = Options {
        limit,
        years: 2023..=2024,
        tz: TimeZone::UTC,
        mounted: SystemTime::UNIX_EPOCH,
        yaml: Some(Yaml {
            bulk: Bulk::Summary,
            inline: 0,
        }),
    };
    let t = Tree::new(fake.clone(), opts);
    (fake, if upload { t.with_uploads() } else { t })
}

/// Every node outside `upload/`, by a walk of a tree whose listings stop at one entry.
async fn views(t: &Tree) -> Vec<Node> {
    let filter = t
        .lookup(&Node::Query, "Modality=CT")
        .await
        .expect("backend")
        .expect("valid filter");
    let mut todo = vec![Node::Root, filter.node];
    let mut seen = Vec::new();
    while let Some(n) = todo.pop() {
        for e in t.children(&n).await.expect("backend") {
            if !matches!(e.node, Node::Upload(_)) {
                todo.push(e.node);
            }
        }
        seen.push(n);
    }
    seen
}

async fn names(t: &Tree, dir: &Node) -> Vec<String> {
    let list = t.children(dir).await.expect("no backend call");
    list.into_iter().map(|e| e.name).collect()
}

async fn node(t: &Tree, dir: &Node, name: &str) -> Node {
    let e = t.lookup(dir, name).await.expect("no backend call");
    e.unwrap_or_else(|| panic!("{name} missing")).node
}

#[tokio::test]
async fn upload_is_listed_only_when_enabled() {
    let (_, off) = tree(100, false);
    assert!(
        !names(&off, &Node::Root)
            .await
            .contains(&"upload".to_owned())
    );
    assert_eq!(
        off.lookup(&Node::Root, "upload").await.expect("fixed"),
        None
    );
    assert_eq!(off.mkdir(&UPLOAD, "a"), Err(Error::ReadOnly));
    assert_eq!(off.kind(&UPLOAD), None);

    let (_, on) = tree(100, true);
    let root = names(&on, &Node::Root).await;
    assert_eq!(root, ["dates", "patients", "query", "studies", "upload"]);
    assert_eq!(node(&on, &Node::Root, "upload").await, UPLOAD);
    assert_eq!(on.parent(&UPLOAD), Some(Node::Root));
    assert_eq!(on.kind(&UPLOAD), Some(Kind::Dir));
}

#[tokio::test]
async fn every_view_outside_upload_refuses_changes() {
    let (fake, t) = tree(1, true);
    let views = views(&t).await;
    let kinds: HashSet<Discriminant<Node>> = views.iter().map(discriminant).collect();
    assert_eq!(kinds.len(), 15, "a node variant is missing from the walk");
    let before = calls(&fake);

    for v in &views {
        assert_eq!(t.mkdir(v, "a"), Err(Error::ReadOnly), "{v:?}");
        assert_eq!(t.rmdir(v, "a"), Err(Error::ReadOnly), "{v:?}");
        assert_eq!(t.unlink(v, "a"), Err(Error::ReadOnly), "{v:?}");
        assert_eq!(
            t.rename(v, "a", v, "b", false),
            Err(Error::ReadOnly),
            "{v:?}"
        );
        assert_eq!(t.rename(v, "a", &UPLOAD, "b", false), Err(Error::CrossView));
        assert_eq!(t.rename(&UPLOAD, "a", v, "b", false), Err(Error::CrossView));
    }
    assert_eq!(calls(&fake), before, "a change reached the backend");
    assert_eq!(names(&t, &UPLOAD).await, Vec::<String>::new());
}

#[tokio::test]
async fn directories_nest_and_keep_their_node_when_moved() {
    let (fake, t) = tree(100, true);
    let a = t.mkdir(&UPLOAD, "a").expect("new").node;
    let b = t.mkdir(&a, "b").expect("new").node;
    assert_eq!(t.mkdir(&UPLOAD, "a"), Err(Error::Exists));
    assert_eq!(t.mkdir(&UPLOAD, "x/y"), Err(Error::Invalid));
    assert_eq!(node(&t, &a, "b").await, b);
    assert_eq!(t.parent(&b), Some(a.clone()));
    let attr = t.attr(&b).await.expect("no backend call").expect("present");
    assert_eq!(attr.kind, Kind::Dir);

    t.rename(&UPLOAD, "a", &UPLOAD, "c", false).expect("moved");
    assert_eq!(names(&t, &UPLOAD).await, ["c"]);
    assert_eq!(node(&t, &UPLOAD, "c").await, a);
    assert_eq!(t.rename(&a, "b", &b, "b", false), Err(Error::Invalid));
    t.rename(&a, "b", &UPLOAD, "b", false).expect("moved up");
    assert_eq!(t.parent(&b), Some(UPLOAD));

    t.mkdir(&b, "d").expect("new");
    assert_eq!(
        t.rename(&UPLOAD, "c", &UPLOAD, "b", true),
        Err(Error::Exists)
    );
    assert_eq!(
        t.rename(&UPLOAD, "c", &UPLOAD, "b", false),
        Err(Error::NotEmpty)
    );
    assert_eq!(t.rmdir(&UPLOAD, "b"), Err(Error::NotEmpty));
    assert_eq!(t.unlink(&UPLOAD, "b"), Err(Error::IsDir));
    t.rmdir(&b, "d").expect("empty");
    t.rename(&UPLOAD, "c", &UPLOAD, "b", false)
        .expect("replaces the empty one");
    assert_eq!(names(&t, &UPLOAD).await, ["b"]);
    assert_eq!(t.kind(&b), None, "the replaced directory is gone");
    assert_eq!(t.attr(&b).await.expect("no backend call"), None);
    t.rmdir(&UPLOAD, "b").expect("empty");
    assert_eq!(t.lookup(&UPLOAD, "b").await.expect("no backend call"), None);
    assert_eq!(t.parent(&a), None);
    assert_eq!(calls(&fake), 0);
}

#[tokio::test]
async fn clones_share_the_namespace() {
    let (_, t) = tree(100, true);
    let other = t.clone();
    t.mkdir(&UPLOAD, "a").expect("new");
    assert_eq!(names(&other, &UPLOAD).await, ["a"]);
}

fn calls(fake: &FakeBackend) -> usize {
    let ops = [
        Op::Patients,
        Op::Studies,
        Op::Series,
        Op::Instances,
        Op::Fetch,
        Op::Store,
    ];
    ops.into_iter().map(|o| fake.calls(o)).sum()
}
