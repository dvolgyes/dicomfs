use std::{
    ops::RangeInclusive,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::SystemTime,
};

use crate::domain::{
    Backend, BackendError, Blob, DateRange, Instance, InstanceKey, Patient, PatientQuery, Series,
    Sink, Study, StudyQuery, Uid,
};
use jiff::{Timestamp, civil::Date, tz::TimeZone};

use tokio::io::AsyncWriteExt;

use crate::vfs::{
    Anchor, Attr, Content, Entry, Kind, Node,
    filter::Filter,
    naming, time,
    upload::{self, Id, Uploads},
    yaml::{self, Yaml},
};

/// Name of the marker file in a listing that stopped at the limit.
pub const TRUNCATED: &str = "_TRUNCATED_use_dates_or_query";

#[derive(Debug, Clone)]
pub struct Options {
    /// Most records a listing shows; see [`TRUNCATED`].
    pub limit: usize,
    /// Years shown in `dates/`.
    pub years: RangeInclusive<i16>,
    /// Zone for local DICOM times without an offset.
    pub tz: TimeZone,
    /// Time of the fixed directories.
    pub mounted: SystemTime,
    /// The YAML view, if shown: `study.yaml`, `series.yaml` and one `.yaml` per instance.
    pub yaml: Option<Yaml>,
}

/// The directory tree over a backend. Its only state is the `upload/` namespace, which
/// clones share.
#[derive(Debug, Clone)]
pub struct Tree {
    backend: Arc<dyn Backend>,
    opts: Options,
    uploads: Option<Arc<Mutex<Uploads>>>,
}

impl Tree {
    pub fn new(backend: Arc<dyn Backend>, opts: Options) -> Self {
        Self {
            backend,
            opts,
            uploads: None,
        }
    }

    /// Shows `upload/`, the only directory whose entries can change.
    #[must_use]
    pub fn with_uploads(mut self) -> Self {
        let u = Uploads::new(self.opts.mounted);
        self.uploads = Some(Arc::new(Mutex::new(u)));
        self
    }

    /// The directory that lists `node`; `None` for the root and for removed entries of
    /// `upload/`.
    pub fn parent(&self, node: &Node) -> Option<Node> {
        match node {
            Node::Upload(id) if *id != Id::ROOT => self.uploads()?.parent(*id).map(Node::Upload),
            _ => node.parent(),
        }
    }

    /// Whether a node is a directory or a file; `None` for a removed entry of `upload/`.
    pub fn kind(&self, node: &Node) -> Option<Kind> {
        match node {
            Node::Upload(id) => self.uploads()?.get(*id).map(|e| upload_attr(e).kind),
            n if n.content().is_some() => Some(Kind::File),
            _ => Some(Kind::Dir),
        }
    }

    /// What reading a file node yields: `None` for a directory, and for an entry of
    /// `upload/` that holds no stored instance.
    pub fn file(&self, node: &Node) -> Option<Content> {
        match node {
            Node::Upload(id) => match &self.uploads()?.get(*id)?.kind {
                upload::Kind::File(f) => {
                    f.stored.as_ref().map(|(k, _)| Content::Instance(k.clone()))
                }
                upload::Kind::Dir(_) => None,
            },
            n => n.content(),
        }
    }

    /// Makes the directory `name` in `dir`.
    pub fn mkdir(&self, dir: &Node, name: &str) -> Result<Entry, upload::Error> {
        let dir = self.writable(dir)?;
        let mut u = self.changes()?;
        let id = u.mkdir(dir, name, SystemTime::now())?;
        upload_entry(&u, id).ok_or(upload::Error::NotFound)
    }

    /// Removes the empty directory `name` from `dir`.
    pub fn rmdir(&self, dir: &Node, name: &str) -> Result<(), upload::Error> {
        let dir = self.writable(dir)?;
        self.changes()?.rmdir(dir, name).map(drop)
    }

    /// Removes the file `name` from `dir`. The server keeps what was stored.
    pub fn unlink(&self, dir: &Node, name: &str) -> Result<(), upload::Error> {
        let dir = self.writable(dir)?;
        self.changes()?.unlink(dir, name).map(drop)
    }

    /// Moves `name` in `dir` to `to_name` in `to`, as [`Uploads::rename`] does. A move between
    /// `upload/` and another view fails with [`upload::Error::CrossView`], so that `mv`
    /// copies, which stores.
    pub fn rename(
        &self,
        dir: &Node,
        name: &str,
        to: &Node,
        to_name: &str,
        noreplace: bool,
    ) -> Result<(), upload::Error> {
        let (from, into) = match (self.writable(dir), self.writable(to)) {
            (Ok(a), Ok(b)) => (a, b),
            (Ok(_), Err(_)) | (Err(_), Ok(_)) => return Err(upload::Error::CrossView),
            (Err(e), Err(_)) => return Err(e),
        };
        self.changes()?
            .rename(from, name, into, to_name, noreplace)
            .map(drop)
    }

    /// Adds the empty file `name` to `dir`. It holds no instance until a store succeeds.
    pub fn create(&self, dir: &Node, name: &str) -> Result<Entry, upload::Error> {
        let dir = self.writable(dir)?;
        let mut u = self.changes()?;
        let id = u.create(dir, name, SystemTime::now())?;
        upload_entry(&u, id).ok_or(upload::Error::NotFound)
    }

    /// The store state of an `upload/` file; `None` for any other node.
    pub fn upload(&self, node: &Node) -> Option<upload::File> {
        let id = self.writable(node).ok()?;
        match &self.uploads()?.get(id)?.kind {
            upload::Kind::File(f) => Some(f.clone()),
            upload::Kind::Dir(_) => None,
        }
    }

    /// Records a change of the content of an `upload/` file, as [`Uploads::change`] does.
    /// Returns `false` for a file that is gone.
    pub fn change(&self, node: &Node) -> bool {
        let (Ok(id), Ok(mut u)) = (self.writable(node), self.changes()) else {
            return false;
        };
        u.change(id).is_ok()
    }

    /// Starts a store of an `upload/` file, as [`Uploads::begin`] does; `None` for a file
    /// that is gone.
    pub fn begin(&self, node: &Node) -> Option<u64> {
        let (Ok(id), Ok(mut u)) = (self.writable(node), self.changes()) else {
            return None;
        };
        u.begin(id).ok()
    }

    /// Records the instance that a store of `generation` created, as [`Uploads::stored`] does.
    pub fn stored(&self, node: &Node, generation: u64, key: InstanceKey) -> bool {
        let (Ok(id), Ok(mut u)) = (self.writable(node), self.changes()) else {
            return false;
        };
        u.stored(id, generation, key, SystemTime::now())
    }

    /// Records a failed store of `generation`, as [`Uploads::failed`] does.
    pub fn failed(&self, node: &Node, generation: u64) -> bool {
        let (Ok(id), Ok(mut u)) = (self.writable(node), self.changes()) else {
            return false;
        };
        u.failed(id, generation)
    }

    /// Removes an `upload/` file wherever it is. Returns whether it was present.
    pub fn remove(&self, node: &Node) -> bool {
        let (Ok(id), Ok(mut u)) = (self.writable(node), self.changes()) else {
            return false;
        };
        u.remove(id)
    }

    /// The `upload/` entry that `dir` is, or [`upload::Error::ReadOnly`] for any other
    /// node. Every change goes through here.
    fn writable(&self, dir: &Node) -> Result<Id, upload::Error> {
        match dir {
            Node::Upload(id) if self.uploads.is_some() => Ok(*id),
            _ => Err(upload::Error::ReadOnly),
        }
    }

    fn changes(&self) -> Result<MutexGuard<'_, Uploads>, upload::Error> {
        self.uploads().ok_or(upload::Error::ReadOnly)
    }

    fn uploads(&self) -> Option<MutexGuard<'_, Uploads>> {
        let m = self.uploads.as_ref()?;
        Some(m.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn upload_children(&self, dir: Id) -> Vec<Entry> {
        let Some(u) = self.uploads() else {
            return Vec::new();
        };
        u.children(dir)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(_, id)| upload_entry(&u, id))
            .collect()
    }

    fn upload_lookup(&self, dir: Id, name: &str) -> Option<Entry> {
        let u = self.uploads()?;
        upload_entry(&u, u.lookup(dir, name).ok()?)
    }

    /// Entries of a directory, sorted by name. A file node has no entries.
    pub async fn children(&self, dir: &Node) -> Result<Vec<Entry>, BackendError> {
        let mut out = match dir {
            Node::Root => {
                let mut out = vec![
                    self.fixed("dates", Node::Dates),
                    self.fixed("patients", Node::Patients),
                    self.fixed("query", Node::Query),
                    self.fixed("studies", Node::Studies),
                ];
                if self.uploads.is_some() {
                    out.push(self.fixed("upload", Node::Upload(Id::ROOT)));
                }
                out
            }
            Node::Upload(id) => self.upload_children(*id),
            Node::Patients => {
                let l = self
                    .backend
                    .patients(&PatientQuery {
                        limit: self.opts.limit,
                    })
                    .await?;
                let mut out: Vec<Entry> = l.items.iter().map(|p| self.patient(p)).collect();
                self.mark(&mut out, dir, l.truncated);
                out
            }
            Node::Patient(p) => {
                let q = StudyQuery {
                    patient: Some(p.clone()),
                    ..StudyQuery::all(self.opts.limit)
                };
                self.studies(dir, &q, &Anchor::Patient(p.clone())).await?
            }
            Node::Studies => {
                self.studies(dir, &StudyQuery::all(self.opts.limit), &Anchor::Uid)
                    .await?
            }
            Node::Dates => self
                .opts
                .years
                .clone()
                .filter_map(|y| {
                    let start = Date::new(y, 1, 1).ok()?;
                    Some(self.calendar(format!("{y:04}"), Node::Year(y), start))
                })
                .collect(),
            Node::Year(y) => (1..=12)
                .filter_map(|m| {
                    let start = Date::new(*y, m, 1).ok()?;
                    Some(self.calendar(format!("{m:02}"), Node::Month(*y, m), start))
                })
                .collect(),
            Node::Month(y, m) => self.days(dir, *y, *m).await?,
            Node::Day(d) => {
                let q = StudyQuery {
                    dates: Some(DateRange::day(*d)),
                    ..StudyQuery::all(self.opts.limit)
                };
                self.studies(dir, &q, &Anchor::Day(*d)).await?
            }
            Node::Filter(f) => match Filter::parse(f) {
                Some(q) => {
                    self.studies(dir, &q.query(self.opts.limit), &Anchor::Query(f.clone()))
                        .await?
                }
                None => Vec::new(),
            },
            Node::Study(a, uid) => self.series(a, uid).await?,
            Node::Series(a, study, series) => self.instances(a, study, series).await?,
            Node::Query | Node::Instance(..) | Node::Yaml(_) | Node::Truncated(_) => Vec::new(),
        };
        out.sort_by(|x, y| x.name.cmp(&y.name));
        out.dedup_by(|x, y| x.name == y.name);
        Ok(out)
    }

    /// The entry called `name` in `dir`, if it exists.
    ///
    /// In `studies/` any study UID resolves, also one beyond the listing limit. In `query/`
    /// any valid filter name resolves, without a server call.
    pub async fn lookup(&self, dir: &Node, name: &str) -> Result<Option<Entry>, BackendError> {
        if let Node::Upload(id) = dir {
            return Ok(self.upload_lookup(*id, name));
        }
        if *dir == Node::Query {
            return Ok(Filter::parse(name).map(|_| self.fixed(name, Node::Filter(name.into()))));
        }
        if *dir == Node::Studies && name != TRUNCATED {
            let Ok(uid) = Uid::parse(name) else {
                return Ok(None);
            };
            if uid.as_str() != name {
                return Ok(None);
            }
            return Ok(self
                .study(&uid)
                .await?
                .map(|s| self.study_entry(&Anchor::Uid, &s)));
        }
        Ok(self
            .children(dir)
            .await?
            .into_iter()
            .find(|e| e.name == name))
    }

    /// The content of a file node in one buffer. Instance content comes from the backend
    /// without a copy.
    pub async fn blob(&self, c: &Content) -> Result<Blob, BackendError> {
        if let Content::Instance(k) = c {
            return self.backend.blob(k).await;
        }
        let mut data = Vec::new();
        self.content(c, &mut data).await?;
        Ok(Arc::new(data))
    }

    /// Writes the content of a file node to `sink` and returns its size.
    ///
    /// YAML content is `NotFound`, without a server call, while the YAML view is off.
    pub async fn content(&self, c: &Content, sink: &mut Sink<'_>) -> Result<u64, BackendError> {
        let text = match c {
            Content::Empty => return Ok(0),
            Content::Instance(k) => return self.backend.fetch(k, sink).await,
            Content::InstanceYaml(k) => {
                let (uid, opts) = (k.instance.clone(), self.yaml()?);
                let mut file = Vec::new();
                self.backend.fetch(k, &mut file).await?;
                tokio::task::spawn_blocking(move || yaml::instance(&file, &uid, opts))
                    .await
                    .map_err(|e| BackendError::Io(e.into()))?
            }
            Content::StudyYaml(uid) => {
                self.yaml()?;
                let study = self.study(uid).await?.ok_or(BackendError::NotFound)?;
                yaml::study(&study, &self.backend.series(uid).await?)
            }
            Content::SeriesYaml(study, series) => {
                self.yaml()?;
                let all = self.backend.series(study).await?;
                let s = all
                    .iter()
                    .find(|s| s.uid == *series)
                    .ok_or(BackendError::NotFound)?;
                yaml::series(s, &self.backend.instances(study, series).await?)
            }
        };
        let text = text.map_err(|e| BackendError::Protocol(e.to_string()))?;
        sink.write_all(text.as_bytes()).await?;
        Ok(text.len() as u64)
    }

    fn yaml(&self) -> Result<Yaml, BackendError> {
        self.opts.yaml.ok_or(BackendError::NotFound)
    }

    /// Attributes of a node, or `None` when it no longer exists.
    pub async fn attr(&self, node: &Node) -> Result<Option<Attr>, BackendError> {
        match node {
            Node::Root => Ok(Some(dir_attr(self.opts.mounted))),
            Node::Filter(f) => Ok(Filter::parse(f).map(|_| dir_attr(self.opts.mounted))),
            Node::Upload(id) => Ok(self.uploads().and_then(|u| u.get(*id).map(upload_attr))),
            Node::Study(Anchor::Uid, uid) => Ok(self
                .study(uid)
                .await?
                .map(|s| self.study_entry(&Anchor::Uid, &s).attr)),
            _ => {
                let parent = node.parent().unwrap_or(Node::Root);
                let siblings = self.children(&parent).await?;
                Ok(siblings
                    .into_iter()
                    .find(|e| e.node == *node)
                    .map(|e| e.attr))
            }
        }
    }

    async fn study(&self, uid: &Uid) -> Result<Option<Study>, BackendError> {
        let q = StudyQuery {
            uid: Some(uid.clone()),
            ..StudyQuery::all(1)
        };
        Ok(self
            .backend
            .studies(&q)
            .await?
            .items
            .into_iter()
            .find(|s| s.uid == *uid))
    }

    async fn studies(
        &self,
        dir: &Node,
        q: &StudyQuery,
        a: &Anchor,
    ) -> Result<Vec<Entry>, BackendError> {
        let l = self.backend.studies(q).await?;
        let mut out: Vec<Entry> = l.items.iter().map(|s| self.study_entry(a, s)).collect();
        self.mark(&mut out, dir, l.truncated);
        Ok(out)
    }

    async fn days(&self, dir: &Node, y: i16, m: i8) -> Result<Vec<Entry>, BackendError> {
        let Ok(first) = Date::new(y, m, 1) else {
            return Ok(Vec::new());
        };
        let range = DateRange {
            first,
            last: first.last_of_month(),
        };
        let q = StudyQuery {
            dates: Some(range),
            ..StudyQuery::all(self.opts.limit)
        };
        let l = self.backend.studies(&q).await?;
        let mut days: Vec<Date> = l
            .items
            .iter()
            .filter_map(|s| time::full_date(s.at.date.as_deref()?))
            .filter(|d| range.contains(*d))
            .collect();
        days.sort();
        days.dedup();
        let mut out: Vec<Entry> = days
            .into_iter()
            .map(|d| self.calendar(format!("{:02}", d.day()), Node::Day(d), d))
            .collect();
        self.mark(&mut out, dir, l.truncated);
        Ok(out)
    }

    async fn series(&self, a: &Anchor, uid: &Uid) -> Result<Vec<Entry>, BackendError> {
        let Some(study) = self.study(uid).await? else {
            return Ok(Vec::new());
        };
        let series = self.backend.series(uid).await?;
        let mut out: Vec<Entry> = series
            .iter()
            .map(|s| self.series_entry(a, &study, s))
            .collect();
        if self.opts.yaml.is_some() {
            let node = Node::Study(a.clone(), uid.clone());
            let time = system(self.study_time(&study));
            out.push(yaml_entry("study.yaml".into(), node, time));
        }
        Ok(out)
    }

    async fn instances(
        &self,
        a: &Anchor,
        study: &Uid,
        series: &Uid,
    ) -> Result<Vec<Entry>, BackendError> {
        let Some(st) = self.study(study).await? else {
            return Ok(Vec::new());
        };
        let all = self.backend.series(study).await?;
        let Some(se) = all.iter().find(|s| s.uid == *series) else {
            return Ok(Vec::new());
        };
        let parent = self.series_time(&st, se);
        let items = self.backend.instances(study, series).await?;
        let mut out: Vec<Entry> = items
            .iter()
            .map(|i| self.instance_entry(a, &st, parent, i))
            .collect();
        if self.opts.yaml.is_some() {
            let described: Vec<Entry> = out
                .iter()
                .map(|e| {
                    let stem = e.name.strip_suffix(".dcm").unwrap_or(&e.name);
                    yaml_entry(format!("{stem}.yaml"), e.node.clone(), e.attr.time)
                })
                .collect();
            out.extend(described);
            let node = Node::Series(a.clone(), study.clone(), series.clone());
            out.push(yaml_entry("series.yaml".into(), node, system(parent)));
        }
        Ok(out)
    }

    fn patient(&self, p: &Patient) -> Entry {
        let id = if p.key.id.is_empty() {
            String::new()
        } else {
            naming::component(&p.key.id)
        };
        let tag = naming::tag(&[&p.key.id, p.key.issuer.as_deref().unwrap_or_default()]);
        let name = naming::join(&[&naming::person(p.name.as_deref()), &id], &tag);
        let time = system(time::moment(&p.latest, None, &self.opts.tz));
        Entry {
            name,
            node: Node::Patient(p.key.clone()),
            attr: dir_attr(time),
        }
    }

    fn study_entry(&self, a: &Anchor, s: &Study) -> Entry {
        let name = match a {
            Anchor::Uid => s.uid.to_string(),
            Anchor::Patient(_) | Anchor::Day(_) | Anchor::Query(_) => {
                let date = naming::component(s.at.date.as_deref().unwrap_or("NODATE"));
                let desc = s
                    .description
                    .as_deref()
                    .map(naming::component)
                    .unwrap_or_default();
                naming::join(&[&date, &desc], &naming::tag(&[s.uid.as_str()]))
            }
        };
        let time = system(self.study_time(s));
        Entry {
            name,
            node: Node::Study(a.clone(), s.uid.clone()),
            attr: dir_attr(time),
        }
    }

    fn series_entry(&self, a: &Anchor, st: &Study, s: &Series) -> Entry {
        let name = match a {
            Anchor::Uid => s.uid.to_string(),
            Anchor::Patient(_) | Anchor::Day(_) | Anchor::Query(_) => {
                let modality = naming::component(s.modality.as_deref().unwrap_or("OT"));
                let number = s.number.map_or_else(|| "NA".to_owned(), |n| n.to_string());
                let desc = s
                    .description
                    .as_deref()
                    .map(naming::component)
                    .unwrap_or_default();
                naming::join(
                    &[&modality, &number, &desc],
                    &naming::tag(&[s.uid.as_str()]),
                )
            }
        };
        let node = Node::Series(a.clone(), st.uid.clone(), s.uid.clone());
        Entry {
            name,
            node,
            attr: dir_attr(system(self.series_time(st, s))),
        }
    }

    fn instance_entry(
        &self,
        a: &Anchor,
        st: &Study,
        parent: Option<Timestamp>,
        i: &Instance,
    ) -> Entry {
        let uid = &i.key.instance;
        let name = match a {
            Anchor::Uid => format!("{uid}.dcm"),
            Anchor::Patient(_) | Anchor::Day(_) | Anchor::Query(_) => {
                format!("{:05}_{uid}.dcm", i.number.unwrap_or(0))
            }
        };
        let time = instance_time(i, st.tz.as_deref(), &self.opts.tz).or(parent);
        let attr = Attr {
            kind: Kind::File,
            size: None,
            time: system(time),
        };
        Entry {
            name,
            node: Node::Instance(a.clone(), i.key.clone()),
            attr,
        }
    }

    fn study_time(&self, s: &Study) -> Option<Timestamp> {
        time::moment(&s.at, s.tz.as_deref(), &self.opts.tz)
    }

    fn series_time(&self, st: &Study, s: &Series) -> Option<Timestamp> {
        time::moment(&s.at, st.tz.as_deref(), &self.opts.tz).or_else(|| self.study_time(st))
    }

    /// A `dates/` directory, timed at the start of its period.
    fn calendar(&self, name: String, node: Node, start: Date) -> Entry {
        let time = system(time::day(start, &self.opts.tz));
        Entry {
            name,
            node,
            attr: dir_attr(time),
        }
    }

    fn fixed(&self, name: &str, node: Node) -> Entry {
        Entry {
            name: name.into(),
            node,
            attr: dir_attr(self.opts.mounted),
        }
    }

    fn mark(&self, out: &mut Vec<Entry>, dir: &Node, truncated: bool) {
        if truncated {
            let attr = Attr {
                kind: Kind::File,
                size: Some(0),
                time: self.opts.mounted,
            };
            out.push(Entry {
                name: TRUNCATED.into(),
                node: Node::Truncated(Box::new(dir.clone())),
                attr,
            });
        }
    }
}

/// The YAML file that describes `node`.
fn yaml_entry(name: String, node: Node, time: SystemTime) -> Entry {
    Entry {
        name,
        node: Node::Yaml(Box::new(node)),
        attr: Attr {
            kind: Kind::File,
            size: None,
            time,
        },
    }
}

/// The entry of `upload/` with `id`; `None` once removed.
fn upload_entry(u: &Uploads, id: Id) -> Option<Entry> {
    let e = u.get(id)?;
    Some(Entry {
        name: e.name.clone(),
        node: Node::Upload(id),
        attr: upload_attr(e),
    })
}

/// A file entry is timed at its last store, and before that at its creation.
fn upload_attr(e: &upload::Entry) -> Attr {
    match &e.kind {
        upload::Kind::Dir(_) => dir_attr(e.time),
        upload::Kind::File(f) => Attr {
            kind: Kind::File,
            size: None,
            time: f.stored.as_ref().map_or(e.time, |(_, t)| *t),
        },
    }
}

fn dir_attr(time: SystemTime) -> Attr {
    Attr {
        kind: Kind::Dir,
        size: None,
        time,
    }
}

/// A missing or unrepresentable time becomes the UNIX epoch.
fn system(t: Option<Timestamp>) -> SystemTime {
    t.and_then(|t| SystemTime::try_from(t).ok())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// The first valid instance time: acquisition DT, acquisition, content, then creation.
fn instance_time(i: &Instance, offset: Option<&str>, tz: &TimeZone) -> Option<Timestamp> {
    i.acquired
        .as_deref()
        .and_then(|dt| time::datetime(dt, offset, tz))
        .or_else(|| time::moment(&i.acquisition, offset, tz))
        .or_else(|| time::moment(&i.content, offset, tz))
        .or_else(|| time::moment(&i.created, offset, tz))
}

#[cfg(test)]
mod tests {
    use crate::domain::{InstanceKey, Moment, Uid};

    use super::*;

    fn at(date: &str, time: &str) -> Moment {
        Moment {
            date: Some(date.into()),
            time: Some(time.into()),
        }
    }

    #[test]
    fn instance_time_takes_the_first_valid_source() {
        let uid = Uid::parse("1.2").expect("valid UID");
        let mut i = Instance {
            key: InstanceKey {
                study: uid.clone(),
                series: uid.clone(),
                instance: uid,
            },
            sop_class: None,
            number: None,
            acquired: Some("20240101010101".into()),
            acquisition: at("20240202", "020202"),
            content: at("20240303", "030303"),
            created: at("20240404", "040404"),
        };
        let utc = TimeZone::UTC;
        let expect = |want: &str, i: &Instance| {
            let t: Timestamp = want.parse().expect("valid timestamp");
            assert_eq!(instance_time(i, None, &utc), Some(t));
        };
        expect("2024-01-01T01:01:01Z", &i);
        i.acquired = Some("garbage".into());
        expect("2024-02-02T02:02:02Z", &i);
        i.acquisition.date = None;
        expect("2024-03-03T03:03:03Z", &i);
        i.content.date = Some("2024-03-03".into());
        expect("2024-04-04T04:04:04Z", &i);
        i.created = Moment::default();
        assert_eq!(instance_time(&i, None, &utc), None);
    }
}
