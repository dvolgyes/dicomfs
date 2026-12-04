//! DIMSE messages on an association: command sets, P-DATA fragments and failures.
//!
//! Error texts never contain PDU content, because data sets carry patient data.

use std::collections::VecDeque;

use crate::domain::{BackendError, Sink, Source, Uid};
use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::tags;
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::{TransferSyntax, entries};
use dicom_ul::{
    association::{
        AsyncAssociation, AsyncClientAssociation, Error as UlError, client::AsyncTlsStream,
    },
    pdu::{PDataValue, PDataValueType, Pdu},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

/// Most bytes of one command set. Real command sets have a few hundred bytes.
const MAX_COMMAND: usize = 64 << 10;
/// Bytes of a PDU that are not fragment data: item length, context ID and control header.
const PDV_HEADER: u32 = 6;

pub(crate) const C_STORE_RQ: u16 = 0x0001;
pub(crate) const C_STORE_RSP: u16 = 0x8001;
pub(crate) const C_GET_RQ: u16 = 0x0010;
pub(crate) const C_GET_RSP: u16 = 0x8010;
pub(crate) const C_FIND_RQ: u16 = 0x0020;
pub(crate) const C_FIND_RSP: u16 = 0x8020;

const NO_DATA: u16 = 0x0101;
const WITH_DATA: u16 = 0x0001;

/// Status values that announce more responses.
pub(crate) fn pending(status: u16) -> bool {
    matches!(status, 0xFF00 | 0xFF01)
}

/// Maps the failure status of a C-FIND or C-GET.
pub(crate) fn failed(op: &str, status: u16) -> BackendError {
    match status {
        0xA700..=0xA7FF => BackendError::Unavailable(format!(
            "{op} failed: the server is out of resources (status {status:04X})"
        )),
        0xFE00 => BackendError::Unavailable(format!("{op} was canceled by the server")),
        _ => BackendError::Protocol(format!("{op} failed with status {status:04X}")),
    }
}

/// A received command set.
#[derive(Debug)]
pub(crate) struct Command {
    pub(crate) pc: u8,
    set: InMemDicomObject,
}

impl Command {
    fn number(&self, tag: Tag) -> Option<u16> {
        self.set.get(tag)?.to_int::<u16>().ok()
    }

    fn required(&self, tag: Tag) -> Result<u16, BackendError> {
        self.number(tag).ok_or_else(|| {
            BackendError::Protocol(format!("the command set has no valid attribute {tag}"))
        })
    }

    pub(crate) fn field(&self) -> Result<u16, BackendError> {
        self.required(tags::COMMAND_FIELD)
    }

    pub(crate) fn status(&self) -> Result<u16, BackendError> {
        self.required(tags::STATUS)
    }

    pub(crate) fn has_data(&self) -> Result<bool, BackendError> {
        Ok(self.required(tags::COMMAND_DATA_SET_TYPE)? != NO_DATA)
    }

    pub(crate) fn message_id(&self) -> Result<u16, BackendError> {
        self.required(tags::MESSAGE_ID)
    }

    /// A count of sub-operations; absent counts are 0.
    pub(crate) fn count(&self, tag: Tag) -> u16 {
        self.number(tag).unwrap_or(0)
    }

    pub(crate) fn uid(&self, tag: Tag) -> Result<Uid, BackendError> {
        let raw = self
            .set
            .get(tag)
            .and_then(|e| e.to_str().ok())
            .unwrap_or_default();
        Uid::parse(raw.trim_end_matches(['\0', ' ']))
            .map_err(|e| BackendError::Protocol(format!("command attribute {tag}: {e}")))
    }
}

/// Encodes a command set. The `CommandGroupLength` is added.
pub(crate) fn command(
    field: u16,
    sop_class: &str,
    with_data: bool,
    extra: impl IntoIterator<Item = DataElement<InMemDicomObject>>,
) -> Result<Vec<u8>, BackendError> {
    let mut elements = vec![
        element(tags::AFFECTED_SOP_CLASS_UID, VR::UI, sop_class),
        element(tags::COMMAND_FIELD, VR::US, field),
        element(
            tags::COMMAND_DATA_SET_TYPE,
            VR::US,
            if with_data { WITH_DATA } else { NO_DATA },
        ),
    ];
    elements.extend(extra);
    let set = InMemDicomObject::command_from_element_iter(elements);
    let mut out = Vec::new();
    set.write_dataset_with_ts(&mut out, &entries::IMPLICIT_VR_LITTLE_ENDIAN.erased())
        .map_err(|e| BackendError::Protocol(format!("cannot encode a command: {e}")))?;
    Ok(out)
}

pub(crate) fn element(
    tag: Tag,
    vr: VR,
    value: impl Into<PrimitiveValue>,
) -> DataElement<InMemDicomObject> {
    DataElement::new(tag, vr, value.into())
}

/// The transfer syntaxes this client reads in query data sets. dicom-ul proposes them for
/// each abstract syntax given without a list.
pub(crate) fn syntax(uid: &str) -> Result<TransferSyntax, BackendError> {
    match uid.trim_end_matches('\0') {
        dicom_dictionary_std::uids::EXPLICIT_VR_LITTLE_ENDIAN => {
            Ok(entries::EXPLICIT_VR_LITTLE_ENDIAN.erased())
        }
        dicom_dictionary_std::uids::IMPLICIT_VR_LITTLE_ENDIAN => {
            Ok(entries::IMPLICIT_VR_LITTLE_ENDIAN.erased())
        }
        _ => Err(BackendError::Protocol(
            "the server accepted a transfer syntax that was not proposed".into(),
        )),
    }
}

/// An association over TCP, or over TLS on TCP.
pub(crate) enum Link {
    Tcp(Box<AsyncClientAssociation<TcpStream>>),
    Tls(Box<AsyncClientAssociation<AsyncTlsStream>>),
}

/// Evaluates `$e` with `$a` bound to the association of `$link`, of either kind.
macro_rules! on {
    ($link:expr, $a:ident => $e:expr) => {
        match $link {
            Link::Tcp($a) => $e,
            Link::Tls($a) => $e,
        }
    };
}

impl Link {
    pub(crate) fn tcp(&mut self) -> &mut TcpStream {
        match self {
            Self::Tcp(a) => a.inner_stream(),
            Self::Tls(a) => a.inner_stream().get_mut().0,
        }
    }

    /// Whether the server sent nothing that is still unread, and did not close the
    /// connection. Bytes in the read buffer of the association, and TLS records that were
    /// read but not yet processed, count as sent.
    fn idle(&mut self) -> bool {
        let quiet = match self {
            Self::Tcp(a) => a.get_mut().1.is_empty(),
            Self::Tls(a) => {
                let (tls, buffered) = a.get_mut();
                buffered.is_empty()
                    && tls
                        .get_mut()
                        .1
                        .process_new_packets()
                        .is_ok_and(|s| s.plaintext_bytes_to_read() == 0 && !s.peer_has_closed())
            }
        };
        let mut byte = [0u8; 1];
        let mut buf = tokio::io::ReadBuf::new(&mut byte);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        quiet && self.tcp().poll_peek(&mut cx, &mut buf).is_pending()
    }
}

/// An established association with a queue of received P-DATA fragments.
pub(crate) struct Channel {
    assoc: Link,
    queue: VecDeque<PDataValue>,
    /// Message ID of the last request.
    last: u16,
}

impl std::fmt::Debug for Channel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Channel")
            .field("queued", &self.queue.len())
            .finish_non_exhaustive()
    }
}

impl Channel {
    pub(crate) fn new(assoc: Link) -> Self {
        Self {
            assoc,
            queue: VecDeque::new(),
            last: 0,
        }
    }

    /// A new message ID for a request; IDs differ between the requests of an association.
    pub(crate) fn message_id(&mut self) -> u16 {
        self.last = self.last.checked_add(1).unwrap_or(1);
        self.last
    }

    /// Whether the association can carry another operation: nothing is pending, and the
    /// server neither closed the connection nor sent anything since the last operation.
    pub(crate) fn usable(&mut self) -> bool {
        self.queue.is_empty() && self.assoc.idle()
    }

    /// The accepted presentation context for `abstract_syntax`, and its transfer syntax.
    pub(crate) fn context(&self, abstract_syntax: &str) -> Option<(u8, &str)> {
        on!(&self.assoc, a => a.presentation_contexts())
            .iter()
            .find(|c| c.abstract_syntax.trim_end_matches('\0') == abstract_syntax)
            .map(|c| (c.id, c.transfer_syntax.as_str()))
    }

    /// The transfer syntax of an accepted presentation context.
    pub(crate) fn syntax_of(&self, pc: u8) -> Result<&str, BackendError> {
        on!(&self.assoc, a => a.presentation_contexts())
            .iter()
            .find(|c| c.id == pc)
            .map(|c| c.transfer_syntax.trim_end_matches('\0'))
            .ok_or_else(|| {
                BackendError::Protocol(format!(
                    "the server used presentation context {pc}, which is not accepted"
                ))
            })
    }

    pub(crate) async fn send(
        &mut self,
        pc: u8,
        command: Vec<u8>,
        data: Option<Vec<u8>>,
    ) -> Result<(), BackendError> {
        let mut values = vec![PDataValue {
            presentation_context_id: pc,
            value_type: PDataValueType::Command,
            is_last: true,
            data: command,
        }];
        if let Some(data) = data {
            values.push(PDataValue {
                presentation_context_id: pc,
                value_type: PDataValueType::Data,
                is_last: true,
                data,
            });
        }
        let pdu = Pdu::PData { data: values };
        on!(&mut self.assoc, a => a.send(&pdu).await).map_err(link)
    }

    /// Sends `len` bytes of `data` as the data set of the message on `pc`, one fragment per
    /// PDU, each PDU no larger than the server accepts and than `limit`.
    pub(crate) async fn send_data(
        &mut self,
        pc: u8,
        data: &mut Source<'_>,
        len: u64,
        limit: u32,
    ) -> Result<(), BackendError> {
        let size = on!(&self.assoc, a => a.acceptor_max_pdu_length())
            .min(limit)
            .checked_sub(PDV_HEADER)
            .filter(|s| *s > 0)
            .ok_or_else(|| BackendError::Protocol("the server accepts no data PDU".into()))?;
        let mut left = len;
        loop {
            let n = usize::try_from(left.min(u64::from(size))).unwrap_or(0);
            let mut buf = vec![0; n];
            data.read_exact(&mut buf).await?;
            left -= n as u64;
            let value = PDataValue {
                presentation_context_id: pc,
                value_type: PDataValueType::Data,
                is_last: left == 0,
                data: buf,
            };
            let pdu = Pdu::PData { data: vec![value] };
            on!(&mut self.assoc, a => a.send(&pdu).await).map_err(link)?;
            if left == 0 {
                return Ok(());
            }
        }
    }

    async fn fragment(&mut self) -> Result<PDataValue, BackendError> {
        loop {
            if let Some(v) = self.queue.pop_front() {
                return Ok(v);
            }
            match on!(&mut self.assoc, a => a.receive().await).map_err(link)? {
                Pdu::PData { data } => self.queue.extend(data),
                Pdu::AbortRQ { .. } => {
                    return Err(BackendError::Unavailable(
                        "the server aborted the association".into(),
                    ));
                }
                _ => {
                    return Err(BackendError::Protocol(
                        "the server sent an unexpected PDU during an operation".into(),
                    ));
                }
            }
        }
    }

    /// Receives the next command set.
    pub(crate) async fn command(&mut self) -> Result<Command, BackendError> {
        let mut bytes = Vec::new();
        let mut pc = None;
        loop {
            let v = self.fragment().await?;
            if !matches!(v.value_type, PDataValueType::Command) {
                return Err(BackendError::Protocol(
                    "the server sent data where a command was due".into(),
                ));
            }
            if pc.is_some_and(|p| p != v.presentation_context_id) {
                return Err(BackendError::Protocol(
                    "a command set spans presentation contexts".into(),
                ));
            }
            pc = Some(v.presentation_context_id);
            if bytes.len() + v.data.len() > MAX_COMMAND {
                return Err(BackendError::Protocol("a command set is too large".into()));
            }
            bytes.extend_from_slice(&v.data);
            if v.is_last {
                break;
            }
        }
        let set = InMemDicomObject::read_dataset_with_ts(
            &bytes[..],
            &entries::IMPLICIT_VR_LITTLE_ENDIAN.erased(),
        )
        .map_err(|_| BackendError::Protocol("a command set cannot be decoded".into()))?;
        Ok(Command {
            pc: pc.unwrap_or_default(),
            set,
        })
    }

    /// The next data fragment of the message on `pc`.
    async fn data_fragment(&mut self, pc: u8) -> Result<PDataValue, BackendError> {
        let v = self.fragment().await?;
        if !matches!(v.value_type, PDataValueType::Data) || v.presentation_context_id != pc {
            return Err(BackendError::Protocol(
                "the data set of a message is missing or on another presentation context".into(),
            ));
        }
        Ok(v)
    }

    /// Receives the data set of the message on `pc`. More than `max` bytes fail.
    pub(crate) async fn data(&mut self, pc: u8, max: u64) -> Result<Vec<u8>, BackendError> {
        let mut out = Vec::new();
        loop {
            let v = self.data_fragment(pc).await?;
            if (out.len() + v.data.len()) as u64 > max {
                return Err(BackendError::TooLarge);
            }
            out.extend_from_slice(&v.data);
            if v.is_last {
                return Ok(out);
            }
        }
    }

    /// Writes the data set of the message on `pc` to `sink` as it arrives.
    pub(crate) async fn stream(
        &mut self,
        pc: u8,
        sink: &mut Sink<'_>,
    ) -> Result<u64, BackendError> {
        let mut n = 0u64;
        loop {
            let v = self.data_fragment(pc).await?;
            sink.write_all(&v.data).await?;
            n += v.data.len() as u64;
            if v.is_last {
                return Ok(n);
            }
        }
    }

    /// Ends the association: a release after a complete operation, else an abort. Failures
    /// of the release are logged only, because the operation already succeeded.
    pub(crate) async fn close(self, complete: bool) {
        let r = if complete {
            on!(self.assoc, a => a.release().await)
        } else {
            on!(self.assoc, a => a.abort().await)
        };
        if let Err(e) = r {
            tracing::debug!(error = %link(e), "association end");
        }
    }
}

/// Maps a failure of the upper layer. The text of a failure that can hold PDU content is
/// replaced.
pub(crate) fn link(e: UlError) -> BackendError {
    use std::io::ErrorKind;
    match e {
        UlError::Timeout { .. } => BackendError::Timeout,
        UlError::Connect { source, .. } if source.kind() == ErrorKind::TimedOut => {
            BackendError::Timeout
        }
        UlError::Connect { source, .. } => {
            BackendError::Unavailable(format!("cannot connect: {source}"))
        }
        UlError::ToAddress { source, .. } => {
            BackendError::Unavailable(format!("cannot resolve the server address: {source}"))
        }
        UlError::Rejected { association_rj, .. } => BackendError::Unavailable(format!(
            "the server rejected the association: {}",
            association_rj.source
        )),
        UlError::NoAcceptedPresentationContexts { .. } => {
            BackendError::Unavailable("the server accepted none of the proposed services".into())
        }
        UlError::Aborted { .. } => {
            BackendError::Unavailable("the server aborted the association".into())
        }
        UlError::ConnectionClosed { .. } => {
            BackendError::Unavailable("the server closed the connection".into())
        }
        UlError::WireRead { source, .. } | UlError::WireSend { source, .. } => {
            BackendError::Unavailable(format!("the connection failed: {source}"))
        }
        UlError::UnexpectedPdu { .. } | UlError::UnknownPdu { .. } => {
            BackendError::Protocol("the server sent an unexpected PDU".into())
        }
        UlError::ReceivePdu { .. } => {
            BackendError::Protocol("the server sent a malformed or too large PDU".into())
        }
        UlError::TlsNotSupported => BackendError::Unavailable(
            "the server gave no valid answer to the association request; a server that \
             expects TLS gives this error"
                .into(),
        ),
        e => BackendError::Unavailable(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use dicom_ul::{
        ClientAssociationOptions, ServerAssociationOptions,
        pdu::{AbortRQSource, Pdu},
    };
    use dicomfs_harness::orthanc::Pki;
    use rustls::{
        ServerConfig,
        crypto::aws_lc_rs,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    };
    use tokio::{net::TcpListener, sync::oneshot};

    use super::Link;
    use crate::dimse::{Config, Dimse, Tls};

    const VERIFICATION: &str = "1.2.840.10008.1.1";

    fn server(pki: &Pki) -> Arc<ServerConfig> {
        let chain = CertificateDer::pem_slice_iter(pki.server_cert.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .expect("server certificate");
        let key = PrivateKeyDer::from_pem_slice(pki.server_key.as_bytes()).expect("server key");
        let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .expect("server TLS");
        Arc::new(config)
    }

    /// An A-ABORT that rustls took from the socket, but that the association did not read,
    /// makes the association unusable.
    #[tokio::test]
    async fn records_that_rustls_holds_make_a_tls_association_unusable() {
        let pki = Pki::generate();
        let tls = server(&pki);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let port = listener.local_addr().expect("address").port();
        let (abort, aborting) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("connection");
            let mut a = ServerAssociationOptions::new()
                .accept_any()
                .with_abstract_syntax(VERIFICATION)
                .tls_config(tls)
                .establish_tls_async(tcp)
                .await
                .expect("association");
            let _ = aborting.await;
            a.send(&Pdu::AbortRQ {
                source: AbortRQSource::ServiceUser,
            })
            .await
            .expect("abort");
            let _ = a.receive().await;
        });
        let dimse = Dimse::new(Config {
            host: "127.0.0.1".into(),
            port,
            called: "ANY".into(),
            calling: "DICOMFS".into(),
            timeout: Duration::from_secs(5),
            max_listing_bytes: 1 << 20,
            keep: Duration::from_secs(5),
            tls: Some(Tls {
                ca: Some(pki.ca.clone().into_bytes()),
                client_cert: None,
            }),
            identity: None,
            allow_insecure: false,
        })
        .expect("configuration");
        let mut ch = dimse
            .open(ClientAssociationOptions::new().with_abstract_syntax(VERIFICATION))
            .await
            .expect("association");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(ch.usable(), "an association that got nothing is usable");

        abort.send(()).expect("server waits");
        let Link::Tls(a) = &mut ch.assoc else {
            panic!("a TLS association");
        };
        let (tcp, conn) = a.inner_stream().get_mut();
        let mut buf = vec![0; 1 << 16];
        let n = loop {
            tcp.readable().await.expect("readable");
            match tcp.try_read(&mut buf) {
                Ok(n) => break n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("read: {e}"),
            }
        };
        assert!(n > 0, "the abort arrived");
        conn.read_tls(&mut &buf[..n]).expect("TLS records");
        assert!(!ch.usable(), "the association holds an abort");
    }
}
