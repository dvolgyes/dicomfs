//! A scripted DIMSE server for fault tests. It answers C-FIND, C-GET and C-STORE as its
//! [`Plan`] says, and records the identifiers and the stores it receives.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::{tags, uids};
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::entries;
use dicom_ul::{
    ServerAssociationOptions,
    association::{AsyncServerAssociation, server::AccessControl},
    pdu::{
        AbortRQSource, AssociationRJServiceUserReason, PDataValue, PDataValueType, Pdu,
        PresentationContextResultReason, UserIdentity,
    },
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

pub(crate) const AE_TITLE: &str = "FAKE";
/// Size of the P-DATA fragments of data sets, so that clients must join them.
const FRAGMENT: usize = 64;

/// How the server answers a C-GET.
#[derive(Debug, Clone)]
pub(crate) enum Get {
    /// Sends `data_set` `copies` times as C-STORE requests for `instance`, then a final
    /// response with `status`.
    Send {
        data_set: InMemDicomObject,
        instance: String,
        copies: usize,
        status: u16,
    },
    /// Sends only a final response.
    Final {
        status: u16,
        completed: u16,
        failed: u16,
    },
    /// Aborts the association.
    Abort,
}

/// How the server answers a C-STORE.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Store {
    /// Receives the data set, then answers with this status.
    Status(u16),
    /// Receives the data set, then answers with a success in a message of this command field.
    Field(u16),
    /// Aborts the association after the command set.
    Abort,
}

/// What the server does after the first operation of an association.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Then {
    /// Answers more operations until the client releases the association.
    Serve,
    /// Requests a release at once.
    Release,
    /// Closes the connection at once.
    Close,
    /// Aborts the association at the next request.
    AbortNext,
    /// Sends an A-ABORT in the same write as the answer to the first store, and keeps the
    /// connection open, so that the client reads both at once.
    AbortWithAnswer,
}

#[derive(Debug, Clone)]
pub(crate) struct Plan {
    /// Pending C-FIND responses, one per match.
    pub(crate) matches: Vec<InMemDicomObject>,
    pub(crate) find_status: u16,
    pub(crate) get: Get,
    pub(crate) store: Store,
    /// Largest PDU the server accepts.
    pub(crate) max_pdu: u32,
    /// Accepts connections but never answers.
    pub(crate) silent: bool,
    pub(crate) then: Then,
    /// Serves TLS with these settings.
    pub(crate) tls: Option<Arc<rustls::ServerConfig>>,
    /// Accepts only associations with this identity: its type (PS3.7 D.3.3.7), primary and
    /// secondary field.
    pub(crate) identity: Option<Claim>,
}

/// A user identity as the server receives it: type, primary and secondary field.
pub(crate) type Claim = (u8, Vec<u8>, Vec<u8>);

/// A connection the server can run an association on.
trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

impl Default for Plan {
    fn default() -> Self {
        Self {
            matches: Vec::new(),
            find_status: 0,
            get: Get::Final {
                status: 0,
                completed: 0,
                failed: 0,
            },
            store: Store::Status(0),
            max_pdu: 16 << 10,
            silent: false,
            then: Then::Serve,
            tls: None,
            identity: None,
        }
    }
}

/// A received C-STORE request.
#[derive(Debug, Clone)]
pub(crate) struct Stored {
    pub(crate) command: InMemDicomObject,
    /// Transfer syntax of the presentation context.
    pub(crate) syntax: String,
    pub(crate) data: Vec<u8>,
    /// Sizes of the received data fragments.
    pub(crate) fragments: Vec<usize>,
}

#[derive(Debug, Default)]
struct Log {
    requests: Vec<InMemDicomObject>,
    stores: Vec<Stored>,
    associations: usize,
    /// Release requests of the client.
    releases: usize,
    /// Identity of each association request.
    claims: Vec<Option<Claim>>,
}

#[derive(Debug)]
pub(crate) struct Scp {
    pub(crate) addr: SocketAddr,
    log: Arc<Mutex<Log>>,
}

impl Scp {
    pub(crate) async fn start(plan: Plan) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("address");
        let log = Arc::new(Mutex::new(Log::default()));
        let seen = log.clone();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let (plan, seen) = (plan.clone(), seen.clone());
                tokio::spawn(async move {
                    if plan.silent {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        drop(tcp);
                        return;
                    }
                    serve(tcp, &plan, &seen).await;
                });
            }
        });
        Self { addr, log }
    }

    /// Identifiers of the received C-FIND and C-GET requests.
    pub(crate) fn requests(&self) -> Vec<InMemDicomObject> {
        self.log.lock().expect("lock").requests.clone()
    }

    pub(crate) fn stores(&self) -> Vec<Stored> {
        self.log.lock().expect("lock").stores.clone()
    }

    /// Established associations and release requests of the client.
    pub(crate) fn associations(&self) -> (usize, usize) {
        let log = self.log.lock().expect("lock");
        (log.associations, log.releases)
    }

    /// Identity of each association request, accepted or not.
    #[allow(dead_code, reason = "only the identity tests read the claims")]
    pub(crate) fn claims(&self) -> Vec<Option<Claim>> {
        self.log.lock().expect("lock").claims.clone()
    }
}

/// Accepts the called AE title of the server, and the identity of the plan; logs each claim.
struct Gate<'a> {
    want: Option<&'a Claim>,
    log: &'a Mutex<Log>,
}

impl AccessControl for Gate<'_> {
    fn check_access(
        &self,
        this_ae_title: &str,
        _calling_ae_title: &str,
        called_ae_title: &str,
        user_identity: Option<&UserIdentity>,
    ) -> Result<(), AssociationRJServiceUserReason> {
        let claim = user_identity.map(|u| {
            let kind = match u.identity_type() {
                dicom_ul::pdu::UserIdentityType::Username => 1,
                dicom_ul::pdu::UserIdentityType::UsernamePassword => 2,
                dicom_ul::pdu::UserIdentityType::Jwt => 5,
                _ => 0,
            };
            (kind, u.primary_field(), u.secondary_field())
        });
        let ok = self.want.is_none_or(|w| claim.as_ref() == Some(w));
        self.log.lock().expect("lock").claims.push(claim);
        if this_ae_title != called_ae_title {
            return Err(AssociationRJServiceUserReason::CalledAETitleNotRecognized);
        }
        if !ok {
            return Err(AssociationRJServiceUserReason::NoReasonGiven);
        }
        Ok(())
    }
}

async fn serve(tcp: TcpStream, plan: &Plan, log: &Mutex<Log>) {
    let options = ServerAssociationOptions::new()
        .ae_access_control(Gate {
            want: plan.identity.as_ref(),
            log,
        })
        .ae_title(AE_TITLE)
        .promiscuous(true)
        .with_transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
        .max_pdu_length(plan.max_pdu)
        .read_timeout(Duration::from_secs(5));
    match &plan.tls {
        Some(t) => {
            if let Ok(a) = options.tls_config(t.clone()).establish_tls_async(tcp).await {
                run(a, plan, log).await;
            }
        }
        None => {
            if let Ok(a) = options.establish_async(tcp).await {
                run(a, plan, log).await;
            }
        }
    }
}

async fn run<S: Stream>(mut a: AsyncServerAssociation<S>, plan: &Plan, log: &Mutex<Log>) {
    log.lock().expect("lock").associations += 1;
    let mut served = false;
    loop {
        if served && plan.then == Then::AbortNext {
            match a.receive().await {
                Ok(Pdu::ReleaseRQ) => {
                    log.lock().expect("lock").releases += 1;
                    let _ = a.send(&Pdu::ReleaseRP).await;
                }
                Ok(_) => {
                    let _ = a.abort().await;
                }
                Err(_) => {}
            }
            return;
        }
        if let Store::Abort = plan.store {
            let Some(Pdu::PData { data }) = a.receive().await.ok() else {
                return;
            };
            if data.iter().any(|v| v.value_type == PDataValueType::Command) {
                let _ = a.abort().await;
                return;
            }
        }
        let Some(m) = request(&mut a, log).await else {
            return;
        };
        if !operation(&mut a, plan, m, log).await {
            return;
        }
        served = true;
        match plan.then {
            Then::Release => {
                let _ = a.send(&Pdu::ReleaseRQ).await;
                let _ = a.receive().await;
                return;
            }
            Then::Close => return,
            Then::Serve | Then::AbortNext | Then::AbortWithAnswer => {}
        }
    }
}

/// Answers one request as `plan` says; false when the association ended.
async fn operation<S: Stream>(
    a: &mut AsyncServerAssociation<S>,
    plan: &Plan,
    m: Message,
    log: &Mutex<Log>,
) -> bool {
    if number(&m.command, tags::COMMAND_FIELD) == 0x0001 {
        return store(a, plan, m, log).await;
    }
    log.lock().expect("lock").requests.push(m.identifier());
    let (pc, command) = (m.pc, m.command);
    let class = text(&command, tags::AFFECTED_SOP_CLASS_UID);
    match number(&command, tags::COMMAND_FIELD) {
        0x0020 => {
            for m in &plan.matches {
                send(a, pc, &response(0x8020, &class, 0xFF00, true, &[]), Some(m)).await;
            }
            let last = response(0x8020, &class, plan.find_status, false, &[]);
            send(a, pc, &last, None).await;
        }
        0x0010 => match &plan.get {
            Get::Abort => {
                let _ = a
                    .send(&Pdu::AbortRQ {
                        source: AbortRQSource::ServiceUser,
                    })
                    .await;
                return false;
            }
            Get::Final {
                status,
                completed,
                failed,
            } => {
                let last = response(0x8010, &class, *status, false, &counts(*completed, *failed));
                send(a, pc, &last, None).await;
            }
            Get::Send {
                data_set,
                instance,
                copies,
                status,
            } => {
                let stored = text(data_set, tags::SOP_CLASS_UID);
                let Some(store) = storage(a, &stored) else {
                    let last = response(0x8010, &class, 0xA702, false, &counts(0, 1));
                    send(a, pc, &last, None).await;
                    return true;
                };
                for _ in 0..*copies {
                    let rq = InMemDicomObject::command_from_element_iter([
                        el(tags::AFFECTED_SOP_CLASS_UID, VR::UI, stored.as_str()),
                        el(tags::COMMAND_FIELD, VR::US, 0x0001_u16),
                        el(tags::MESSAGE_ID, VR::US, 7_u16),
                        el(tags::PRIORITY, VR::US, 0_u16),
                        el(tags::COMMAND_DATA_SET_TYPE, VR::US, 0_u16),
                        el(tags::AFFECTED_SOP_INSTANCE_UID, VR::UI, instance.as_str()),
                    ]);
                    send(a, store, &rq, Some(data_set)).await;
                    if request(a, log).await.is_none() {
                        return false;
                    }
                }
                let n = u16::try_from(*copies).expect("few copies");
                let last = response(0x8010, &class, *status, false, &counts(n, 0));
                send(a, pc, &last, None).await;
            }
        },
        _ => return false,
    }
    true
}

/// Records a C-STORE request and answers it as `plan` says; false when the association ended.
async fn store<S: Stream>(
    a: &mut AsyncServerAssociation<S>,
    plan: &Plan,
    m: Message,
    log: &Mutex<Log>,
) -> bool {
    let (field, status) = match plan.store {
        Store::Status(s) => (0x8001, s),
        Store::Field(f) => (f, 0),
        Store::Abort => return false,
    };
    let syntax = a
        .presentation_contexts()
        .iter()
        .find(|c| c.id == m.pc)
        .map(|c| c.transfer_syntax.trim_end_matches('\0').to_owned())
        .unwrap_or_default();
    let class = text(&m.command, tags::AFFECTED_SOP_CLASS_UID);
    let instance = text(&m.command, tags::AFFECTED_SOP_INSTANCE_UID);
    let pc = m.pc;
    log.lock().expect("lock").stores.push(Stored {
        command: m.command,
        syntax,
        data: m.data,
        fragments: m.fragments,
    });
    let rsp = response(
        field,
        &class,
        status,
        false,
        &[el(tags::AFFECTED_SOP_INSTANCE_UID, VR::UI, instance)],
    );
    if plan.then == Then::AbortWithAnswer {
        let mut command = Vec::new();
        rsp.write_dataset_with_ts(&mut command, &entries::IMPLICIT_VR_LITTLE_ENDIAN.erased())
            .expect("encode command");
        let mut bytes = Vec::new();
        for pdu in [
            Pdu::PData {
                data: vec![PDataValue {
                    presentation_context_id: pc,
                    value_type: PDataValueType::Command,
                    is_last: true,
                    data: command,
                }],
            },
            Pdu::AbortRQ {
                source: AbortRQSource::ServiceUser,
            },
        ] {
            dicom_ul::write_pdu(&mut bytes, &pdu).expect("encode PDU");
        }
        let s = a.inner_stream();
        let _ = s.write_all(&bytes).await;
        let _ = s.flush().await;
        let _ = a.receive().await;
        return false;
    }
    send(a, pc, &rsp, None).await;
    true
}

/// The accepted presentation context for the storage `class`.
fn storage<S>(a: &AsyncServerAssociation<S>, class: &str) -> Option<u8> {
    a.presentation_contexts()
        .iter()
        .find(|c| {
            c.reason == PresentationContextResultReason::Acceptance
                && c.abstract_syntax.trim_end_matches('\0') == class
        })
        .map(|c| c.id)
}

fn counts(completed: u16, failed: u16) -> Vec<DataElement<InMemDicomObject>> {
    vec![
        el(tags::NUMBER_OF_REMAINING_SUBOPERATIONS, VR::US, 0_u16),
        el(tags::NUMBER_OF_COMPLETED_SUBOPERATIONS, VR::US, completed),
        el(tags::NUMBER_OF_FAILED_SUBOPERATIONS, VR::US, failed),
        el(tags::NUMBER_OF_WARNING_SUBOPERATIONS, VR::US, 0_u16),
    ]
}

fn response(
    field: u16,
    class: &str,
    status: u16,
    with_data: bool,
    extra: &[DataElement<InMemDicomObject>],
) -> InMemDicomObject {
    let mut elements = vec![
        el(tags::AFFECTED_SOP_CLASS_UID, VR::UI, class),
        el(tags::COMMAND_FIELD, VR::US, field),
        el(tags::MESSAGE_ID_BEING_RESPONDED_TO, VR::US, 1_u16),
        el(
            tags::COMMAND_DATA_SET_TYPE,
            VR::US,
            if with_data { 0_u16 } else { 0x0101 },
        ),
        el(tags::STATUS, VR::US, status),
    ];
    elements.extend_from_slice(extra);
    InMemDicomObject::command_from_element_iter(elements)
}

/// One received message.
struct Message {
    pc: u8,
    command: InMemDicomObject,
    data: Vec<u8>,
    fragments: Vec<usize>,
}

impl Message {
    /// The data set as an identifier; empty without a data set.
    fn identifier(&self) -> InMemDicomObject {
        if self.data.is_empty() {
            InMemDicomObject::new_empty()
        } else {
            decode(&self.data)
        }
    }
}

/// Receives one message: the context, the command set and the data set (empty without one).
/// A release request is answered and ends the association.
async fn request<S: Stream>(
    a: &mut AsyncServerAssociation<S>,
    log: &Mutex<Log>,
) -> Option<Message> {
    let (mut command, mut data, mut pc) = (Vec::new(), Vec::new(), 0);
    let mut fragments = Vec::new();
    let mut command_done = false;
    loop {
        let values = match a.receive().await.ok()? {
            Pdu::PData { data } => data,
            Pdu::ReleaseRQ => {
                log.lock().expect("lock").releases += 1;
                let _ = a.send(&Pdu::ReleaseRP).await;
                return None;
            }
            _ => return None,
        };
        for v in values {
            pc = v.presentation_context_id;
            if v.value_type == PDataValueType::Command {
                command.extend_from_slice(&v.data);
                command_done = v.is_last;
            } else {
                fragments.push(v.data.len());
                data.extend_from_slice(&v.data);
                if v.is_last {
                    let command = decode_command(&command);
                    return Some(Message {
                        pc,
                        command,
                        data,
                        fragments,
                    });
                }
            }
        }
        if command_done {
            let c = decode_command(&command);
            if number(&c, tags::COMMAND_DATA_SET_TYPE) == 0x0101 {
                return Some(Message {
                    pc,
                    command: c,
                    data,
                    fragments,
                });
            }
        }
    }
}

async fn send<S: Stream>(
    a: &mut AsyncServerAssociation<S>,
    pc: u8,
    command: &InMemDicomObject,
    data: Option<&InMemDicomObject>,
) {
    let mut bytes = Vec::new();
    command
        .write_dataset_with_ts(&mut bytes, &entries::IMPLICIT_VR_LITTLE_ENDIAN.erased())
        .expect("encode command");
    let value = |value_type, is_last, data| PDataValue {
        presentation_context_id: pc,
        value_type,
        is_last,
        data,
    };
    let _ = a
        .send(&Pdu::PData {
            data: vec![value(PDataValueType::Command, true, bytes)],
        })
        .await;
    if let Some(d) = data {
        let mut bytes = Vec::new();
        d.write_dataset_with_ts(&mut bytes, &entries::EXPLICIT_VR_LITTLE_ENDIAN.erased())
            .expect("encode data set");
        let chunks: Vec<_> = bytes.chunks(FRAGMENT).collect();
        for (i, c) in chunks.iter().enumerate() {
            let last = i + 1 == chunks.len();
            let _ = a
                .send(&Pdu::PData {
                    data: vec![value(PDataValueType::Data, last, c.to_vec())],
                })
                .await;
        }
    }
}

fn decode_command(bytes: &[u8]) -> InMemDicomObject {
    InMemDicomObject::read_dataset_with_ts(bytes, &entries::IMPLICIT_VR_LITTLE_ENDIAN.erased())
        .expect("command set")
}

fn decode(bytes: &[u8]) -> InMemDicomObject {
    InMemDicomObject::read_dataset_with_ts(bytes, &entries::EXPLICIT_VR_LITTLE_ENDIAN.erased())
        .expect("data set")
}

pub(crate) fn el(
    tag: Tag,
    vr: VR,
    value: impl Into<PrimitiveValue>,
) -> DataElement<InMemDicomObject> {
    DataElement::new(tag, vr, value.into())
}

pub(crate) fn text(o: &InMemDicomObject, tag: Tag) -> String {
    o.get(tag)
        .and_then(|e| e.to_str().ok())
        .map(|s| s.trim_end_matches(['\0', ' ']).to_owned())
        .unwrap_or_default()
}

fn number(o: &InMemDicomObject, tag: Tag) -> u16 {
    o.get(tag)
        .and_then(|e| e.to_int::<u16>().ok())
        .unwrap_or_default()
}
