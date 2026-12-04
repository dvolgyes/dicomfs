use std::time::SystemTime;

use crate::domain::{InstanceKey, PatientKey, Uid};
use jiff::civil::Date;

use crate::vfs::upload::Id;

/// Where a study directory is attached. It also selects the naming style below it.
///
/// One study appears in several views. Each position is a distinct node, because the
/// kernel does not allow one directory inode under two parents.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Anchor {
    /// `patients/<patient>/`: descriptive names.
    Patient(PatientKey),
    /// `studies/`: UID names.
    Uid,
    /// `dates/<YYYY>/<MM>/<DD>/`: descriptive names.
    Day(Date),
    /// `query/<filter>/`, by the directory name as given: descriptive names.
    Query(String),
}

/// A position in the tree.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Node {
    Root,
    Patients,
    Studies,
    Dates,
    /// `query/`: lists nothing; any valid filter name resolves.
    Query,
    Year(i16),
    Month(i16, i8),
    Day(Date),
    /// A `query/` directory, by its name as given, so that one filter has one name.
    Filter(String),
    Patient(PatientKey),
    Study(Anchor, Uid),
    Series(Anchor, Uid, Uid),
    Instance(Anchor, InstanceKey),
    /// The YAML file that describes a study, series or instance node.
    Yaml(Box<Node>),
    /// The empty marker file in a listing that stopped at the limit.
    Truncated(Box<Node>),
    /// An entry of `upload/`, or `upload/` itself with [`Id::ROOT`]. A rename keeps the node.
    Upload(Id),
}

/// What reading a file node yields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    Empty,
    Instance(InstanceKey),
    InstanceYaml(InstanceKey),
    StudyYaml(Uid),
    SeriesYaml(Uid, Uid),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attr {
    pub kind: Kind,
    /// `None` until the content has been fetched once.
    pub size: Option<u64>,
    /// The semantic time of the node.
    pub time: SystemTime,
}

/// A named child of a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub node: Node,
    pub attr: Attr,
}

impl Node {
    /// The directory that lists this node; `None` for the root and for the entries of
    /// `upload/`, whose parent only the tree knows.
    pub(crate) fn parent(&self) -> Option<Node> {
        Some(match self {
            Node::Upload(id) if *id == Id::ROOT => Node::Root,
            Node::Root | Node::Upload(_) => return None,
            Node::Patients | Node::Studies | Node::Dates | Node::Query => Node::Root,
            Node::Filter(_) => Node::Query,
            Node::Year(_) => Node::Dates,
            Node::Month(y, _) => Node::Year(*y),
            Node::Day(d) => Node::Month(d.year(), d.month()),
            Node::Patient(_) => Node::Patients,
            Node::Study(Anchor::Patient(p), _) => Node::Patient(p.clone()),
            Node::Study(Anchor::Uid, _) => Node::Studies,
            Node::Study(Anchor::Day(d), _) => Node::Day(*d),
            Node::Study(Anchor::Query(f), _) => Node::Filter(f.clone()),
            Node::Series(a, study, _) => Node::Study(a.clone(), study.clone()),
            Node::Instance(a, k) => Node::Series(a.clone(), k.study.clone(), k.series.clone()),
            Node::Yaml(n) => match &**n {
                Node::Instance(..) => n.parent()?,
                _ => (**n).clone(),
            },
            Node::Truncated(dir) => (**dir).clone(),
        })
    }

    /// The content of a file node; `None` for a directory and for the entries of `upload/`.
    pub(crate) fn content(&self) -> Option<Content> {
        match self {
            Node::Instance(_, k) => Some(Content::Instance(k.clone())),
            Node::Truncated(_) => Some(Content::Empty),
            Node::Yaml(n) => match &**n {
                Node::Study(_, uid) => Some(Content::StudyYaml(uid.clone())),
                Node::Series(_, st, se) => Some(Content::SeriesYaml(st.clone(), se.clone())),
                Node::Instance(_, k) => Some(Content::InstanceYaml(k.clone())),
                _ => None,
            },
            _ => None,
        }
    }
}
