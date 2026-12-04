//! The fake backend stores uploads into its archive.

use std::io::Cursor;

use dicomfs::domain::{Backend, StudyQuery, Upload, UploadError, validate};
use dicomfs::testkit::{Archive, FakeBackend, Op, fixture};

#[tokio::test]
async fn a_stored_file_is_listed_and_fetched_back() {
    let fake = FakeBackend::new(Archive::default());
    let file = fixture::standard().remove(0);
    let item = validate(Cursor::new(&file), 1 << 20).expect("valid fixture");

    fake.store(&mut file.as_slice(), &item)
        .await
        .expect("stored");

    let studies = fake.studies(&StudyQuery::all(10)).await.expect("studies");
    assert_eq!(studies.items.len(), 1);
    assert_eq!(studies.items[0].uid, item.key.study);
    let mut back = Vec::new();
    fake.fetch(&item.key, &mut back).await.expect("fetch");
    assert_eq!(back, file);
    assert_eq!(fake.calls(Op::Store), 1);
}

#[tokio::test]
async fn a_refused_store_changes_nothing() {
    let fake = FakeBackend::new(Archive::default());
    fake.set_refusal(Some(|| UploadError::Exists));
    let file = fixture::standard().remove(0);
    let item = validate(Cursor::new(&file), 1 << 20).expect("valid fixture");

    let e = fake.store(&mut file.as_slice(), &item).await;

    assert!(matches!(e, Err(UploadError::Exists)), "{e:?}");
    let studies = fake.studies(&StudyQuery::all(10)).await.expect("studies");
    assert_eq!(studies.items.len(), 0);
    assert_eq!(fake.calls(Op::Store), 1);
}
