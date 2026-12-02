//! A scripted DIMSE server for fault tests. It answers C-FIND and C-GET as its [`Plan`]
//! says, and records the identifiers it receives.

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
    association::AsyncServerAssociation,
    pdu::{PDataValue, PDataValueType, Pdu, PresentationContextResultReason},
};
use tokio::net::{TcpListener, TcpStream};

pub(crate) const AE_TITLE: &str = "FAKE";
const FIND: &str = "1.2.840.10008.5.1.4.1.2.2.1";
const GET: &str = "1.2.840.10008.5.1.4.1.2.2.3";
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

#[derive(Debug, Clone)]
pub(crate) struct Plan {
    /// Pending C-FIND responses, one per match.
    pub(crate) matches: Vec<InMemDicomObject>,
    pub(crate) find_status: u16,
    pub(crate) get: Get,
    /// Accepts connections but never answers.
    pub(crate) silent: bool,
}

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
            silent: false,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Scp {
    pub(crate) addr: SocketAddr,
    /// Identifiers of the received C-FIND and C-GET requests.
    pub(crate) requests: Arc<Mutex<Vec<InMemDicomObject>>>,
}

impl Scp {
    pub(crate) async fn start(plan: Plan) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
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
        Self { addr, requests }
    }

    pub(crate) fn requests(&self) -> Vec<InMemDicomObject> {
        self.requests.lock().expect("lock").clone()
    }
}

async fn serve(tcp: TcpStream, plan: &Plan, seen: &Mutex<Vec<InMemDicomObject>>) {
    let Ok(mut a) = ServerAssociationOptions::new()
        .accept_called_ae_title()
        .ae_title(AE_TITLE)
        .promiscuous(true)
        .with_transfer_syntax(uids::EXPLICIT_VR_LITTLE_ENDIAN)
        .read_timeout(Duration::from_secs(5))
        .establish_async(tcp)
        .await
    else {
        return;
    };
    let Some((pc, command, identifier)) = request(&mut a).await else {
        return;
    };
    seen.lock().expect("lock").push(identifier);
    let class = text(&command, tags::AFFECTED_SOP_CLASS_UID);
    match number(&command, tags::COMMAND_FIELD) {
        0x0020 => {
            for m in &plan.matches {
                send(
                    &mut a,
                    pc,
                    &response(0x8020, &class, 0xFF00, true, &[]),
                    Some(m),
                )
                .await;
            }
            let last = response(0x8020, &class, plan.find_status, false, &[]);
            send(&mut a, pc, &last, None).await;
        }
        0x0010 => match &plan.get {
            Get::Abort => {
                let _ = a.abort().await;
                return;
            }
            Get::Final {
                status,
                completed,
                failed,
            } => {
                let last = response(0x8010, &class, *status, false, &counts(*completed, *failed));
                send(&mut a, pc, &last, None).await;
            }
            Get::Send {
                data_set,
                instance,
                copies,
                status,
            } => {
                let Some(store) = storage(&a) else {
                    return;
                };
                let stored = text(data_set, tags::SOP_CLASS_UID);
                for _ in 0..*copies {
                    let rq = InMemDicomObject::command_from_element_iter([
                        el(tags::AFFECTED_SOP_CLASS_UID, VR::UI, stored.as_str()),
                        el(tags::COMMAND_FIELD, VR::US, 0x0001_u16),
                        el(tags::MESSAGE_ID, VR::US, 7_u16),
                        el(tags::PRIORITY, VR::US, 0_u16),
                        el(tags::COMMAND_DATA_SET_TYPE, VR::US, 0_u16),
                        el(tags::AFFECTED_SOP_INSTANCE_UID, VR::UI, instance.as_str()),
                    ]);
                    send(&mut a, store, &rq, Some(data_set)).await;
                    if request(&mut a).await.is_none() {
                        return;
                    }
                }
                let n = u16::try_from(*copies).expect("few copies");
                let last = response(0x8010, &class, *status, false, &counts(n, 0));
                send(&mut a, pc, &last, None).await;
            }
        },
        _ => return,
    }
    while let Ok(pdu) = a.receive().await {
        if matches!(pdu, Pdu::ReleaseRQ) {
            let _ = a.send(&Pdu::ReleaseRP).await;
            return;
        }
    }
}

/// The accepted presentation context for any storage class.
fn storage(a: &AsyncServerAssociation<TcpStream>) -> Option<u8> {
    a.presentation_contexts()
        .iter()
        .find(|c| {
            c.reason == PresentationContextResultReason::Acceptance
                && !matches!(c.abstract_syntax.trim_end_matches('\0'), FIND | GET)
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

/// Receives one message: the context, the command set and the data set (empty without one).
async fn request(
    a: &mut AsyncServerAssociation<TcpStream>,
) -> Option<(u8, InMemDicomObject, InMemDicomObject)> {
    let (mut command, mut data, mut pc) = (Vec::new(), Vec::new(), 0);
    let mut command_done = false;
    loop {
        let Pdu::PData { data: values } = a.receive().await.ok()? else {
            return None;
        };
        for v in values {
            pc = v.presentation_context_id;
            if v.value_type == PDataValueType::Command {
                command.extend_from_slice(&v.data);
                command_done = v.is_last;
            } else {
                data.extend_from_slice(&v.data);
                if v.is_last {
                    return Some((pc, decode_command(&command), decode(&data)));
                }
            }
        }
        if command_done {
            let c = decode_command(&command);
            if number(&c, tags::COMMAND_DATA_SET_TYPE) == 0x0101 {
                return Some((pc, c, InMemDicomObject::new_empty()));
            }
        }
    }
}

async fn send(
    a: &mut AsyncServerAssociation<TcpStream>,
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
