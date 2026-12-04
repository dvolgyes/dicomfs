//! C-GET of one instance, received as a C-STORE sub-operation on the same association.

use crate::domain::{BackendError, InstanceKey, Sink};
use dicom_core::VR;
use dicom_dictionary_std::{tags, uids};
use dicom_object::FileMetaTableBuilder;
use tokio::io::AsyncWriteExt;

use crate::dimse::{
    find::{self, Level},
    wire::{self, C_GET_RQ, C_GET_RSP, C_STORE_RQ, C_STORE_RSP, Channel, element},
};

/// Study Root Query/Retrieve Information Model - GET.
pub(crate) const STUDY_ROOT: &str = "1.2.840.10008.5.1.4.1.2.2.3";

/// Implementation Class UID of dicomfs, written into the file meta group.
const IMPLEMENTATION: &str = "2.25.119122311356980066629143948407786147333";
const VERSION: &str = shorten(concat!("DICOMFS_", env!("CARGO_PKG_VERSION")));

/// `name` cut to 16 bytes, the limit of the VR SH of the Implementation Version Name. A
/// pre-release version, such as 0.2.0-rc.1, makes the name longer.
const fn shorten(name: &str) -> &str {
    if name.len() <= 16 {
        name
    } else {
        name.split_at(16).0
    }
}

/// Transfer syntaxes proposed for the storage sub-operation, one presentation context each,
/// so that the server can send the instance as it is stored.
#[expect(deprecated, reason = "servers still store retired syntaxes")]
pub(crate) const SYNTAXES: &[&str] = &[
    uids::EXPLICIT_VR_LITTLE_ENDIAN,
    uids::IMPLICIT_VR_LITTLE_ENDIAN,
    uids::DEFLATED_EXPLICIT_VR_LITTLE_ENDIAN,
    uids::EXPLICIT_VR_BIG_ENDIAN,
    uids::ENCAPSULATED_UNCOMPRESSED_EXPLICIT_VR_LITTLE_ENDIAN,
    uids::JPEG_BASELINE8_BIT,
    uids::JPEG_EXTENDED12_BIT,
    uids::JPEG_LOSSLESS,
    uids::JPEG_LOSSLESS_SV1,
    uids::JPEGLS_LOSSLESS,
    uids::JPEGLS_NEAR_LOSSLESS,
    uids::JPEG2000_LOSSLESS,
    uids::JPEG2000,
    uids::JPEG2000MC_LOSSLESS,
    uids::JPEG2000MC,
    uids::HTJ2K_LOSSLESS,
    uids::HTJ2K_LOSSLESS_RPCL,
    uids::HTJ2K,
    uids::JPEGXL_LOSSLESS,
    uids::JPEGXLJPEG_RECOMPRESSION,
    uids::JPEGXL,
    uids::RLE_LOSSLESS,
    uids::MPEG2MPML,
    uids::MPEG2MPHL,
    uids::MPEG4HP41,
    uids::MPEG4HP41BD,
    uids::HEVCMP51,
    uids::HEVCM10P51,
];

/// Sends a C-GET for `key` and writes the received instance to `sink` as a Part 10 file.
/// Returns its size.
pub(crate) async fn run(
    ch: &mut Channel,
    key: &InstanceKey,
    sink: &mut Sink<'_>,
) -> Result<u64, BackendError> {
    let (pc, ts) = ch.context(STUDY_ROOT).ok_or_else(|| {
        BackendError::Unavailable("the server does not offer Study Root C-GET".into())
    })?;
    let ts = wire::syntax(ts)?;
    let mut o = find::identifier(Level::Image, &[]);
    find::set(&mut o, tags::STUDY_INSTANCE_UID, key.study.as_str());
    find::set(&mut o, tags::SERIES_INSTANCE_UID, key.series.as_str());
    find::set(&mut o, tags::SOP_INSTANCE_UID, key.instance.as_str());
    let mut data = Vec::new();
    o.write_dataset_with_ts(&mut data, &ts)
        .map_err(|e| BackendError::Protocol(format!("cannot encode a query: {e}")))?;
    let command = wire::command(
        C_GET_RQ,
        STUDY_ROOT,
        true,
        [
            element(tags::MESSAGE_ID, VR::US, ch.message_id()),
            element(tags::PRIORITY, VR::US, 0_u16),
        ],
    )?;
    ch.send(pc, command, Some(data)).await?;

    let mut size = None;
    loop {
        let c = ch.command().await?;
        match c.field()? {
            C_STORE_RQ => {
                if size.is_some() {
                    return Err(BackendError::Protocol(
                        "the server sent more than one instance".into(),
                    ));
                }
                size = Some(store(ch, &c, key, sink).await?);
            }
            C_GET_RSP if c.pc == pc => {
                let status = c.status()?;
                if wire::pending(status) {
                    continue;
                }
                return finish(&c, status, size, sink).await;
            }
            _ => {
                return Err(BackendError::Protocol(
                    "the server answered a C-GET with another message".into(),
                ));
            }
        }
    }
}

/// Receives one C-STORE request into `sink` and confirms it.
async fn store(
    ch: &mut Channel,
    c: &wire::Command,
    key: &InstanceKey,
    sink: &mut Sink<'_>,
) -> Result<u64, BackendError> {
    let class = c.uid(tags::AFFECTED_SOP_CLASS_UID)?;
    let instance = c.uid(tags::AFFECTED_SOP_INSTANCE_UID)?;
    if instance != key.instance {
        return Err(BackendError::Protocol(
            "the server sent another instance than requested".into(),
        ));
    }
    if !c.has_data()? {
        return Err(BackendError::Protocol(
            "a C-STORE request has no data set".into(),
        ));
    }
    let id = c.message_id()?;
    let syntax = ch.syntax_of(c.pc)?.to_owned();
    let head = header(class.as_str(), instance.as_str(), &syntax)?;
    sink.write_all(&head).await?;
    let n = ch.stream(c.pc, sink).await?;
    let rsp = wire::command(
        C_STORE_RSP,
        class.as_str(),
        false,
        [
            element(tags::MESSAGE_ID_BEING_RESPONDED_TO, VR::US, id),
            element(tags::STATUS, VR::US, 0_u16),
            element(tags::AFFECTED_SOP_INSTANCE_UID, VR::UI, instance.as_str()),
        ],
    )?;
    ch.send(c.pc, rsp, None).await?;
    Ok(head.len() as u64 + n)
}

/// Decides the result from the final C-GET response.
async fn finish(
    c: &wire::Command,
    status: u16,
    size: Option<u64>,
    sink: &mut Sink<'_>,
) -> Result<u64, BackendError> {
    match (size, status) {
        (Some(n), 0x0000 | 0xB000) => {
            sink.flush().await?;
            Ok(n)
        }
        (None, _) if no_suboperations(c) => Err(BackendError::NotFound),
        (None, 0x0000 | 0xB000) => Err(BackendError::Unavailable(
            "the server sent no instance and reported failed sub-operations".into(),
        )),
        (_, s) => Err(wire::failed("C-GET", s)),
    }
}

fn no_suboperations(c: &wire::Command) -> bool {
    [
        tags::NUMBER_OF_COMPLETED_SUBOPERATIONS,
        tags::NUMBER_OF_FAILED_SUBOPERATIONS,
        tags::NUMBER_OF_WARNING_SUBOPERATIONS,
    ]
    .into_iter()
    .all(|t| c.count(t) == 0)
}

/// Preamble, magic and file meta group of a Part 10 file.
fn header(class: &str, instance: &str, syntax: &str) -> Result<Vec<u8>, BackendError> {
    let meta = FileMetaTableBuilder::new()
        .media_storage_sop_class_uid(class)
        .media_storage_sop_instance_uid(instance)
        .transfer_syntax(syntax)
        .implementation_class_uid(IMPLEMENTATION)
        .implementation_version_name(VERSION)
        .build()
        .map_err(|e| BackendError::Protocol(format!("cannot build the file meta group: {e}")))?;
    let mut out = vec![0; 128];
    out.extend_from_slice(b"DICM");
    meta.write(&mut out)
        .map_err(|e| BackendError::Protocol(format!("cannot write the file meta group: {e}")))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use dicom_object::InMemDicomObject;
    use dicom_transfer_syntax_registry::entries;

    use super::*;

    fn parses_as(bytes: &[u8], expected: &InMemDicomObject) -> bool {
        dicom_object::OpenFileOptions::new()
            .from_reader(&bytes[128..])
            .is_ok_and(|f| f.into_inner() == *expected)
    }

    #[test]
    fn the_header_and_the_data_set_form_a_readable_file() {
        let mut o = InMemDicomObject::new_empty();
        find::set(&mut o, tags::SOP_INSTANCE_UID, "1.2.3.44");
        find::set(&mut o, tags::PATIENT_NAME, "DOE^JANE");
        let mut file = header(
            uids::CT_IMAGE_STORAGE,
            "1.2.3.44",
            uids::EXPLICIT_VR_LITTLE_ENDIAN,
        )
        .expect("header");
        o.write_dataset_with_ts(&mut file, &entries::EXPLICIT_VR_LITTLE_ENDIAN.erased())
            .expect("data set");
        assert!(parses_as(&file, &o));
        let f = dicom_object::OpenFileOptions::new()
            .from_reader(&file[128..])
            .expect("file");
        assert_eq!(f.meta().transfer_syntax(), uids::EXPLICIT_VR_LITTLE_ENDIAN);
        assert_eq!(f.meta().media_storage_sop_instance_uid(), "1.2.3.44");
        assert!(VERSION.len() <= 16, "{VERSION}");
    }

    #[test]
    fn a_long_version_name_is_cut_to_16_bytes() {
        assert_eq!(shorten("DICOMFS_0.2.0-rc.1"), "DICOMFS_0.2.0-rc");
        assert_eq!(shorten("DICOMFS_0.1.0"), "DICOMFS_0.1.0");
    }
}
