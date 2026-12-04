//! DIMSE (C-FIND, C-GET, C-STORE) backend for dicomfs.
//!
//! Queries use the Study Root information model. A retrieve is a C-GET: the server sends the
//! instance as a C-STORE sub-operation on the same association, so dicomfs needs no listening
//! port. An association that completes its operation is kept for a short time and carries the
//! next operation with the same presentation contexts (see [`KEEP`]). A C-FIND or C-GET that
//! fails on such an association runs once more on a new one, unless it timed out or already
//! wrote data; a C-STORE never runs twice, because its file is read only once. Without
//! [`Tls`], the connection is not encrypted: use DIMSE on trusted networks only. Besides the
//! AE title, dicomfs can claim an [`Identity`]; a passcode or token needs TLS to a host
//! other than loopback, unless [`Config::allow_insecure`]. Errors and logs carry no patient
//! data, no PDU content, and no secret.

mod classes;
mod find;
mod get;
mod pool;
mod store;
mod tls;
mod wire;

pub use pool::KEEP;

use std::{fmt, net::IpAddr, task::Poll, time::Duration};

use crate::domain::{
    Backend, BackendError, BackendId, ClientCert, Instance, InstanceKey, Listing, Patient,
    PatientQuery, Series, Sink, Study, StudyQuery, Uid, attributes,
};
use async_trait::async_trait;
use dicom_dictionary_std::tags;
use dicom_object::InMemDicomObject;
use dicom_ul::{ClientAssociationOptions, association::Error as UlError};

use crate::dimse::{
    classes::{Classes, Counted},
    find::{Found, Level},
    pool::{Key, Pool},
    tls::Connector,
    wire::{Channel, Link},
};

/// Most records of one unlimited listing (series of a study, instances of a series).
const MAX_RECORDS: usize = 1_000_000;
/// Largest PDU that dicomfs accepts.
const MAX_PDU: u32 = 128 << 10;
/// Most bytes of the fields of an [`Identity`] together. The user information of the
/// association request, which also holds other items, has at most 65535 bytes. A server can
/// also refuse a request that is larger than its largest PDU, often 16 KiB.
const MAX_IDENTITY: usize = 65_000;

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
    /// How long an association that completed its operation waits for the next one; zero
    /// releases it at once. See [`KEEP`].
    pub keep: Duration,
    /// TLS settings; `None` connects without TLS.
    pub tls: Option<Tls>,
    /// Identity that dicomfs claims in each association request.
    pub identity: Option<Identity>,
    /// Allows a passcode or token without TLS to a host other than loopback.
    pub allow_insecure: bool,
}

/// TLS settings of the connection to the peer. The server certificate must hold the name of
/// [`Config::host`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tls {
    /// PEM certificates of authorities trusted in addition to the system roots.
    pub ca: Option<Vec<u8>>,
    /// Certificate that the client shows when the server asks for one.
    pub client_cert: Option<ClientCert>,
}

/// User Identity Negotiation (PS3.7 D.3.3.7). The server is not asked to confirm it, and a
/// server that ignores it accepts any identity. `Debug` hides the passcode and the token.
#[derive(Clone, PartialEq, Eq)]
pub enum Identity {
    User(String),
    Password {
        user: String,
        password: String,
    },
    /// A JSON Web Token.
    Jwt(String),
}

impl Identity {
    fn secret(&self) -> bool {
        !matches!(self, Self::User(_))
    }

    fn check(&self) -> Result<(), ConfigError> {
        let fields: [&str; 2] = match self {
            Self::User(u) => [u, ""],
            Self::Password { user, password } if !password.is_empty() => [user, password],
            Self::Password { .. } => return Err(ConfigError::Identity),
            Self::Jwt(t) => [t, ""],
        };
        if fields[0].is_empty() || fields[0].len() + fields[1].len() > MAX_IDENTITY {
            return Err(ConfigError::Identity);
        }
        Ok(())
    }
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::User(u) => f.debug_tuple("User").field(u).finish(),
            Self::Password { user, .. } => f
                .debug_struct("Password")
                .field("user", user)
                .finish_non_exhaustive(),
            Self::Jwt(_) => f.write_str("Jwt(..)"),
        }
    }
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
    #[error("the DIMSE host is not a valid TLS server name")]
    ServerName,
    #[error("the CA file holds no valid PEM certificate")]
    Ca,
    #[error(
        "the client certificate and key must be PEM files that hold certificates and one \
         private key, of a type that TLS supports, and the key must match the certificate"
    )]
    ClientCert,
    #[error("cannot set up TLS: {0}")]
    Tls(String),
    #[error(
        "the DIMSE user name, passcode or token is empty, or they have more than {MAX_IDENTITY} \
         bytes together"
    )]
    Identity,
    #[error(
        "a DIMSE passcode or token needs TLS to a host other than loopback; without TLS it \
         crosses the network in clear"
    )]
    Insecure,
}

/// A DIMSE peer that supports Study Root C-FIND and C-GET, and C-STORE for uploads.
#[derive(Debug)]
pub struct Dimse {
    id: BackendId,
    config: Config,
    tls: Option<Connector>,
    classes: Classes,
    pool: Pool,
}

impl Dimse {
    pub fn new(config: Config) -> Result<Self, ConfigError> {
        if config.host.trim().is_empty() {
            return Err(ConfigError::Host);
        }
        title(&config.called, "called")?;
        title(&config.calling, "calling")?;
        let secret = match &config.identity {
            Some(i) => {
                i.check()?;
                i.secret()
            }
            None => false,
        };
        let tls = config
            .tls
            .as_ref()
            .map(|t| Connector::new(&config.host, t))
            .transpose()?;
        if tls.is_none() && !loopback(&config.host) {
            if secret && !config.allow_insecure {
                return Err(ConfigError::Insecure);
            }
            tracing::warn!("DIMSE traffic is not encrypted; use it on trusted networks only");
            if secret {
                tracing::warn!("the DIMSE passcode or token crosses the network in clear");
            }
        }
        Ok(Self {
            id: BackendId::new(
                "dimse",
                &format!("{}@{}:{}", config.called, config.host, config.port),
            ),
            pool: Pool::new(config.keep),
            config,
            tls,
            classes: Classes::default(),
        })
    }

    /// Keeps a complete association for the next operation with `key`, else aborts it.
    async fn end(&self, key: Key, ch: Channel, complete: bool) {
        if complete {
            self.pool.put(key, ch);
        } else {
            ch.close(false).await;
        }
    }

    /// Establishes an association with the proposed presentation contexts of `options`.
    async fn open(&self, options: ClientAssociationOptions<'_>) -> Result<Channel, BackendError> {
        self.associate(options).await?.map_err(wire::link)
    }

    /// As [`Self::open`], but a failure of the upper layer stays unmapped; the outer error is
    /// the overall timeout. The overall deadline is checked first: it starts before the read
    /// timeout of the upper layer, which with TLS support reports every failed read of the
    /// answer as `TlsNotSupported`.
    async fn associate(
        &self,
        options: ClientAssociationOptions<'_>,
    ) -> Result<Result<Channel, UlError>, BackendError> {
        let c = &self.config;
        let options = options
            .calling_ae_title(c.calling.as_str())
            .called_ae_title(c.called.as_str())
            .max_pdu_length(MAX_PDU)
            .connection_timeout(c.timeout)
            .read_timeout(c.timeout)
            .write_timeout(c.timeout);
        let options = match &c.identity {
            Some(Identity::User(u)) => options.username(u.as_str()),
            Some(Identity::Password { user, password }) => {
                options.username_password(user.as_str(), password.as_str())
            }
            Some(Identity::Jwt(t)) => options.jwt(t.as_str()),
            None => options,
        };
        let address = (c.host.as_str(), c.port);
        let link = async {
            match &self.tls {
                Some(t) => options
                    .tls_config(t.config.clone())
                    .server_name(&t.name)
                    .establish_tls_async(address)
                    .await
                    .map(|a| Link::Tls(Box::new(a))),
                None => options
                    .establish_async(address)
                    .await
                    .map(|a| Link::Tcp(Box::new(a))),
            }
        };
        let mut deadline = std::pin::pin!(tokio::time::sleep(c.timeout));
        let mut link = std::pin::pin!(link);
        let link = std::future::poll_fn(|cx| {
            if deadline.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err(BackendError::Timeout));
            }
            link.as_mut().poll(cx).map(Ok)
        })
        .await?;
        let mut link = match link {
            Ok(l) => l,
            Err(e) => return Ok(Err(e)),
        };
        link.tcp().set_nodelay(true)?;
        Ok(Ok(Channel::new(link)))
    }

    /// Runs one C-FIND. See [`find::run`].
    async fn find(
        &self,
        identifier: &InMemDicomObject,
        wanted: usize,
    ) -> Result<Found, BackendError> {
        if let Some(ch) = self.pool.take(&Key::Find) {
            match self.find_on(ch, identifier, wanted).await {
                Err(e) if again(&e) => {
                    tracing::debug!(error = %e, "a C-FIND failed on a kept association");
                }
                r => return r,
            }
        }
        let ch = self
            .open(ClientAssociationOptions::new().with_abstract_syntax(find::STUDY_ROOT))
            .await?;
        self.find_on(ch, identifier, wanted).await
    }

    async fn find_on(
        &self,
        mut ch: Channel,
        identifier: &InMemDicomObject,
        wanted: usize,
    ) -> Result<Found, BackendError> {
        let r = find::run(&mut ch, identifier, wanted, self.config.max_listing_bytes).await;
        self.end(Key::Find, ch, matches!(&r, Ok(f) if !f.cut)).await;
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
        let k = Key::Get(class.clone());
        if let Some(ch) = self.pool.take(&k) {
            let mut counted = Counted::new(sink);
            match self.retrieve_on(ch, key, class, &mut counted).await {
                Err(e) if counted.written == 0 && again(&e) => {
                    tracing::debug!(error = %e, "a C-GET failed on a kept association");
                }
                r => return r,
            }
        }
        let mut options = ClientAssociationOptions::new()
            .with_abstract_syntax(get::STUDY_ROOT)
            .with_role_selection(class.as_str(), false, true);
        for &ts in get::SYNTAXES {
            options = options.with_presentation_context(class.as_str(), vec![ts]);
        }
        let ch = self.open(options).await?;
        self.retrieve_on(ch, key, class, sink).await
    }

    async fn retrieve_on(
        &self,
        mut ch: Channel,
        key: &InstanceKey,
        class: &Uid,
        sink: &mut Sink<'_>,
    ) -> Result<u64, BackendError> {
        let r = get::run(&mut ch, key, sink).await;
        self.end(Key::Get(class.clone()), ch, r.is_ok()).await;
        r
    }
}

/// Whether a read that failed on a kept association runs again on a new one: the failures
/// that an association the server ended can cause.
fn again(e: &BackendError) -> bool {
    matches!(
        e,
        BackendError::Unavailable(_) | BackendError::Protocol(_) | BackendError::Io(_)
    )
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
            keep: KEEP,
            tls: None,
            identity: None,
            allow_insecure: false,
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
