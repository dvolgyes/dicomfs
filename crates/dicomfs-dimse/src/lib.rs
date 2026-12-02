//! DIMSE (C-FIND, C-GET, C-STORE) backend for dicomfs.
//!
//! Each operation uses its own association with the Study Root information model. A
//! retrieve is a C-GET: the server sends the instance as a C-STORE sub-operation on the same
//! association, so dicomfs needs no listening port. A store is a C-STORE on an association of
//! its own. The connection is not encrypted, and the only identity is the AE title: use DIMSE
//! on trusted networks only. Errors and logs carry no patient data and no PDU content.

mod classes;
mod find;
mod get;
mod store;
mod wire;

use std::{net::IpAddr, time::Duration};

use async_trait::async_trait;
use dicom_dictionary_std::tags;
use dicom_object::InMemDicomObject;
use dicom_ul::{ClientAssociationOptions, association::Error as UlError};
use dicomfs_core::{
    Backend, BackendError, BackendId, Instance, InstanceKey, Listing, Patient, PatientQuery,
    Series, Sink, Study, StudyQuery, Uid, attributes,
};

use crate::{
    classes::{Classes, Counted},
    find::{Found, Level},
    wire::Channel,
};

/// Most records of one unlimited listing (series of a study, instances of a series).
const MAX_RECORDS: usize = 1_000_000;
/// Largest PDU that dicomfs accepts.
const MAX_PDU: u32 = 128 << 10;

/// Settings of a DIMSE peer.
#[derive(Debug, Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    /// AE title of the server.
    pub called: String,
    /// AE title of dicomfs.
    pub calling: String,
    /// Limit of association setup and of each wait for a message.
    pub timeout: Duration,
    /// Most bytes of the matches of one C-FIND.
    pub max_listing_bytes: u64,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("the DIMSE host is empty")]
    Host,
    #[error(
        "the {0} AE title must have 1 to 16 printable ASCII characters, no backslash, \
         and not only spaces"
    )]
    AeTitle(&'static str),
}

/// A DIMSE peer that supports Study Root C-FIND and C-GET, and C-STORE for uploads.
#[derive(Debug)]
pub struct Dimse {
    id: BackendId,
    config: Config,
    classes: Classes,
}

impl Dimse {
    pub fn new(config: Config) -> Result<Self, ConfigError> {
        if config.host.trim().is_empty() {
            return Err(ConfigError::Host);
        }
        title(&config.called, "called")?;
        title(&config.calling, "calling")?;
        if !loopback(&config.host) {
            tracing::warn!(
                "DIMSE traffic is not encrypted and the server only knows the AE title of \
                 dicomfs; use it on trusted networks only"
            );
        }
        Ok(Self {
            id: BackendId::new(
                "dimse",
                &format!("{}@{}:{}", config.called, config.host, config.port),
            ),
            config,
            classes: Classes::default(),
        })
    }

    /// Establishes an association with the proposed presentation contexts of `options`.
    async fn open(&self, options: ClientAssociationOptions<'_>) -> Result<Channel, BackendError> {
        self.associate(options).await?.map_err(wire::link)
    }

    /// As [`Self::open`], but a failure of the upper layer stays unmapped; the outer error is
    /// the overall timeout.
    async fn associate(
        &self,
        options: ClientAssociationOptions<'_>,
    ) -> Result<Result<Channel, UlError>, BackendError> {
        let c = &self.config;
        let assoc = options
            .calling_ae_title(c.calling.as_str())
            .called_ae_title(c.called.as_str())
            .max_pdu_length(MAX_PDU)
            .connection_timeout(c.timeout)
            .read_timeout(c.timeout)
            .write_timeout(c.timeout)
            .establish_async((c.host.as_str(), c.port));
        let assoc = tokio::time::timeout(c.timeout, assoc)
            .await
            .map_err(|_| BackendError::Timeout)?;
        let mut assoc = match assoc {
            Ok(a) => a,
            Err(e) => return Ok(Err(e)),
        };
        assoc.inner_stream().set_nodelay(true)?;
        Ok(Ok(Channel::new(assoc)))
    }

    /// Runs one C-FIND on its own association. See [`find::run`].
    async fn find(
        &self,
        identifier: &InMemDicomObject,
        wanted: usize,
    ) -> Result<Found, BackendError> {
        let mut ch = self
            .open(ClientAssociationOptions::new().with_abstract_syntax(find::STUDY_ROOT))
            .await?;
        let r = find::run(&mut ch, identifier, wanted, self.config.max_listing_bytes).await;
        ch.close(matches!(&r, Ok(f) if !f.cut)).await;
        r
    }

    /// Returns the matches and whether more matches exist than `limit`. Without a limit,
    /// more than [`MAX_RECORDS`] matches fail.
    async fn search(
        &self,
        identifier: &InMemDicomObject,
        limit: Option<usize>,
    ) -> Result<(Vec<InMemDicomObject>, bool), BackendError> {
        let Found { mut objects, cut } =
            self.find(identifier, limit.unwrap_or(MAX_RECORDS)).await?;
        match (cut, limit) {
            (false, _) => Ok((objects, false)),
            (true, Some(l)) => {
                objects.truncate(l);
                Ok((objects, true))
            }
            (true, None) => Err(BackendError::TooLarge),
        }
    }

    /// The SOP class of an instance, from an IMAGE level C-FIND.
    async fn class(&self, key: &InstanceKey) -> Result<Uid, BackendError> {
        let mut o = find::identifier(Level::Image, &[tags::SOP_CLASS_UID]);
        find::set(&mut o, tags::STUDY_INSTANCE_UID, key.study.as_str());
        find::set(&mut o, tags::SERIES_INSTANCE_UID, key.series.as_str());
        find::set(&mut o, tags::SOP_INSTANCE_UID, key.instance.as_str());
        let (objects, _) = self.search(&o, Some(1)).await?;
        let o = objects.first().ok_or(BackendError::NotFound)?;
        let raw = o
            .get(tags::SOP_CLASS_UID)
            .and_then(|e| e.to_str().ok())
            .unwrap_or_default();
        Uid::parse(raw.trim_end_matches(['\0', ' '])).map_err(|_| {
            BackendError::Protocol("the server reported no valid SOP class for the instance".into())
        })
    }

    /// A C-GET that offers the storage role for `class` in every known transfer syntax, so
    /// that the server can send the stored encoding.
    async fn retrieve(
        &self,
        key: &InstanceKey,
        class: &Uid,
        sink: &mut Sink<'_>,
    ) -> Result<u64, BackendError> {
        let mut options = ClientAssociationOptions::new()
            .with_abstract_syntax(get::STUDY_ROOT)
            .with_role_selection(class.as_str(), false, true);
        for &ts in get::SYNTAXES {
            options = options.with_presentation_context(class.as_str(), vec![ts]);
        }
        let mut ch = self.open(options).await?;
        let r = get::run(&mut ch, key, sink).await;
        ch.close(r.is_ok()).await;
        r
    }
}

fn title(ae: &str, role: &'static str) -> Result<(), ConfigError> {
    let valid = (1..=16).contains(&ae.len())
        && ae.bytes().all(|b| (b' '..=b'~').contains(&b) && b != b'\\')
        && !ae.trim().is_empty();
    if valid {
        Ok(())
    } else {
        Err(ConfigError::AeTitle(role))
    }
}

fn loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

#[async_trait]
impl Backend for Dimse {
    fn id(&self) -> &BackendId {
        &self.id
    }

    /// Patients are derived from the study listing, as for DICOMweb, so that both backends
    /// show the same patients.
    async fn patients(&self, q: &PatientQuery) -> Result<Listing<Patient>, BackendError> {
        let studies = self.studies(&StudyQuery::all(q.limit)).await?;
        Ok(Listing {
            items: Patient::from_studies(&studies.items),
            truncated: studies.truncated,
        })
    }

    /// The server matches first; the exact conditions are checked again here, because
    /// servers interpret wildcards in values and partial dates in their own ways.
    async fn studies(&self, q: &StudyQuery) -> Result<Listing<Study>, BackendError> {
        let (objects, truncated) = self.search(&find::studies(q), Some(q.limit)).await?;
        let items = find::convert(&objects, attributes::study)
            .into_iter()
            .filter(|s| q.uid.as_ref().is_none_or(|u| *u == s.uid))
            .filter(|s| q.patient.as_ref().is_none_or(|p| *p == s.patient))
            .filter(|s| q.dates.is_none_or(|r| r.matches(s.at.date.as_deref())))
            .collect();
        Ok(Listing { items, truncated })
    }

    async fn series(&self, study: &Uid) -> Result<Vec<Series>, BackendError> {
        let mut o = find::identifier(Level::Series, attributes::SERIES);
        find::set(&mut o, tags::STUDY_INSTANCE_UID, study.as_str());
        let (mut objects, _) = self.search(&o, None).await?;
        for o in &mut objects {
            find::fill(o, tags::STUDY_INSTANCE_UID, study);
        }
        Ok(find::convert(&objects, attributes::series))
    }

    async fn instances(&self, study: &Uid, series: &Uid) -> Result<Vec<Instance>, BackendError> {
        let mut o = find::identifier(Level::Image, attributes::INSTANCE);
        find::set(&mut o, tags::STUDY_INSTANCE_UID, study.as_str());
        find::set(&mut o, tags::SERIES_INSTANCE_UID, series.as_str());
        let (mut objects, _) = self.search(&o, None).await?;
        for o in &mut objects {
            find::fill(o, tags::STUDY_INSTANCE_UID, study);
            find::fill(o, tags::SERIES_INSTANCE_UID, series);
        }
        let instances = find::convert(&objects, attributes::instance);
        self.classes.remember(
            instances
                .iter()
                .filter_map(|i| Some((i.key.instance.clone(), i.sop_class.clone()?))),
        );
        Ok(instances)
    }

    /// A C-GET for the SOP class that a listing or a store of this backend reported, else for
    /// the class from a C-FIND. A remembered class that retrieves nothing is queried again,
    /// unless the attempt timed out. The file meta group is written by dicomfs; the data set
    /// is the server's.
    async fn fetch(&self, key: &InstanceKey, sink: &mut Sink<'_>) -> Result<u64, BackendError> {
        if let Some(class) = self.classes.get(&key.instance) {
            let mut counted = Counted::new(sink);
            match self.retrieve(key, &class, &mut counted).await {
                Err(e) if counted.written == 0 && !matches!(e, BackendError::Timeout) => {
                    tracing::debug!(error = %e, "a retrieve with the remembered SOP class failed");
                    self.classes.forget(&key.instance);
                }
                r => return r,
            }
        }
        let class = self.class(key).await?;
        self.classes
            .remember([(key.instance.clone(), class.clone())]);
        self.retrieve(key, &class, sink).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(called: &str, calling: &str) -> Config {
        Config {
            host: "127.0.0.1".into(),
            port: 104,
            called: called.into(),
            calling: calling.into(),
            timeout: Duration::from_secs(1),
            max_listing_bytes: 1 << 20,
        }
    }

    #[test]
    fn ae_titles_are_checked() {
        for ok in ["A", "ORTHANC", "SIXTEEN_CHARS_OK", "MY AE", "a-b.c"] {
            assert!(Dimse::new(config(ok, "DICOMFS")).is_ok(), "{ok}");
        }
        for bad in ["", "   ", "SEVENTEEN_CHARS_X", "A\\B", "TAB\t", "Ünï"] {
            assert_eq!(
                Dimse::new(config(bad, "DICOMFS")).map(|_| ()),
                Err(ConfigError::AeTitle("called")),
                "{bad:?}"
            );
            assert_eq!(
                Dimse::new(config("ORTHANC", bad)).map(|_| ()),
                Err(ConfigError::AeTitle("calling")),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn an_empty_host_is_refused() {
        let mut c = config("ORTHANC", "DICOMFS");
        c.host = " ".into();
        assert_eq!(Dimse::new(c).map(|_| ()), Err(ConfigError::Host));
    }

    #[test]
    fn loopback_hosts_are_recognized() {
        for h in ["localhost", "127.0.0.1", "127.8.9.1", "::1", "[::1]"] {
            assert!(loopback(h), "{h}");
        }
        for h in ["pacs.example", "10.0.0.1", "localhost.example"] {
            assert!(!loopback(h), "{h}");
        }
    }
}
