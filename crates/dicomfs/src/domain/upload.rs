//! Upload contract: validation of a DICOM Part 10 file and the store operation.

use std::{
    fmt, io,
    io::{BufReader, Read, Seek, SeekFrom},
};

use async_trait::async_trait;
use dicom_core::{DataElement, Length, Tag, VR, header::DataElementHeader};
use dicom_dictionary_std::{tags, uids};
use dicom_object::InMemDicomObject;
use dicom_parser::{DynStatefulDecoder, StatefulDecode};
use dicom_transfer_syntax_registry::{TransferSyntax, TransferSyntaxIndex, TransferSyntaxRegistry};
use tokio::io::AsyncRead;

use crate::domain::{
    InstanceKey, PatientKey, Uid,
    attributes::{self, RecordError},
};

const PREAMBLE: u64 = 128;
const VALUE_MAX: u32 = 1024;
const DEPTH_MAX: usize = 64;
const ITEM: Tag = Tag(0xFFFE, 0xE000);
const ITEM_END: Tag = Tag(0xFFFE, 0xE00D);
const SEQUENCE_END: Tag = Tag(0xFFFE, 0xE0DD);

/// Identity and encoding of an instance, taken from a Part 10 file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub key: InstanceKey,
    pub patient: PatientKey,
    pub class: Uid,
    /// Transfer syntax of the data set.
    pub syntax: Uid,
    /// Offset of the data set, after the file meta group.
    pub data_offset: u64,
    /// File size in bytes.
    pub len: u64,
}

/// Outcome of a successful store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Receipt {
    /// Warnings the server reported: status codes and reasons, never data-set values.
    pub warnings: Vec<String>,
}

/// Failure of a store.
#[derive(Debug, thiserror::Error)]
pub enum UploadError {
    #[error("the server already holds this instance")]
    Exists,
    #[error("the server refused the instance: {0}")]
    Refused(String),
    #[error("access denied by the server")]
    Unauthorized,
    #[error("request timed out")]
    Timeout,
    #[error("server unavailable: {0}")]
    Unavailable(String),
    #[error("the instance is larger than the server accepts")]
    TooLarge,
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("local I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Content of a file to store.
pub type Source<'a> = dyn AsyncRead + Send + Unpin + 'a;

/// Write access to a DICOM archive.
#[async_trait]
pub trait Upload: Send + Sync + fmt::Debug {
    /// Stores one Part 10 file with the identity `item`; `file` reads from its start and holds
    /// `item.len` bytes.
    async fn store(&self, file: &mut Source<'_>, item: &Item) -> Result<Receipt, UploadError>;
}

/// The file is not a complete, storable Part 10 file.
///
/// Messages name offsets, tags and reasons, never data-set values.
#[derive(Debug, thiserror::Error)]
pub enum Invalid {
    #[error("file is larger than the limit of {limit} bytes")]
    TooLarge { limit: u64 },
    #[error("not a valid DICOM file: {reason} at offset {at}")]
    Malformed { reason: &'static str, at: u64 },
    #[error("invalid {0}")]
    Attribute(#[from] RecordError),
    #[error("cannot read the file: {0}")]
    Io(#[from] io::Error),
}

fn malformed<T>(reason: &'static str, at: u64) -> Result<T, Invalid> {
    Err(Invalid::Malformed { reason, at })
}

/// Checks that `file` is a complete Part 10 file of at most `limit` bytes and returns its identity.
///
/// The file meta group and the data set must parse to the exact end of the file, nested
/// sequences and encapsulated pixel data included; the meta group must name the same SOP
/// class and instance as the data set. Memory use does not depend on the file size.
pub fn validate<R: Read + Seek>(file: R, limit: u64) -> Result<Item, Invalid> {
    inspect(file, limit, true)
}

/// Reads the identity of a Part 10 file of at most `limit` bytes, without checking the rest.
///
/// The file meta group and the data set up to the Series Instance UID must parse, and the
/// identifying UIDs must be valid; content after them is not read. A file without an identity,
/// such as an empty or non-DICOM file, fails.
pub fn identify<R: Read + Seek>(file: R, limit: u64) -> Result<Item, Invalid> {
    inspect(file, limit, false)
}

fn inspect<R: Read + Seek>(mut file: R, limit: u64, full: bool) -> Result<Item, Invalid> {
    let len = file.seek(SeekFrom::End(0))?;
    if len > limit {
        return Err(Invalid::TooLarge { limit });
    }
    file.rewind()?;
    let mut r = BufReader::new(file);
    let mut head = [0; 132];
    if r.read_exact(&mut head).is_err() || &head[128..] != b"DICM" {
        return malformed("no DICM prefix", PREAMBLE);
    }

    let explicit = ts(uids::EXPLICIT_VR_LITTLE_ENDIAN, 0)?;
    let mut meta = InMemDicomObject::new_empty();
    let data_offset = {
        let mut dec = decoder(&mut r, explicit, PREAMBLE + 4)?;
        let at = dec.position();
        let h = header(&mut dec)?;
        if h.tag != tags::FILE_META_INFORMATION_GROUP_LENGTH || h.len != Length(4) {
            return malformed("no meta group length", at);
        }
        let group = dec
            .read_value(&h)
            .ok()
            .and_then(|v| v.to_int::<u32>().ok())
            .map_or_else(|| malformed("meta group length", at), Ok)?;
        let end = dec.position() + u64::from(group);
        if end > len {
            return malformed("meta group beyond the end of the file", at);
        }
        let range = (h.tag, Tag(0x0002, 0xFFFF));
        Walk::new(&mut dec, end, range, false, None).run(&META, &mut meta)?;
        end
    };

    let syntax = attributes::uid(&meta, tags::TRANSFER_SYNTAX_UID)?;
    let ts = ts(syntax.as_str(), data_offset)?;
    if !(ts.is_codec_free() || ts.is_encapsulated_pixel_data()) {
        return malformed("unsupported transfer syntax", data_offset);
    }
    let implicit = syntax.as_str() == uids::IMPLICIT_VR_LITTLE_ENDIAN;
    let mut data = InMemDicomObject::new_empty();
    let mut dec = decoder(&mut r, ts, data_offset)?;
    let range = (Tag(0x0002, 0xFFFF), Tag(0xFFFF, 0xFFFF));
    let stop = (!full).then_some(tags::SERIES_INSTANCE_UID);
    Walk::new(&mut dec, len, range, implicit, stop).run(&DATA, &mut data)?;

    let instance = attributes::instance(&data)?;
    let class = attributes::uid(&data, tags::SOP_CLASS_UID)?;
    if full && attributes::uid(&meta, tags::MEDIA_STORAGE_SOP_CLASS_UID)? != class {
        return malformed("meta SOP class differs from the data set", data_offset);
    }
    if full
        && attributes::uid(&meta, tags::MEDIA_STORAGE_SOP_INSTANCE_UID)? != instance.key.instance
    {
        return malformed("meta SOP instance differs from the data set", data_offset);
    }
    Ok(Item {
        key: instance.key,
        patient: attributes::study(&data)?.patient,
        class,
        syntax,
        data_offset,
        len,
    })
}

const META: [Tag; 3] = [
    tags::MEDIA_STORAGE_SOP_CLASS_UID,
    tags::MEDIA_STORAGE_SOP_INSTANCE_UID,
    tags::TRANSFER_SYNTAX_UID,
];

const DATA: [Tag; 7] = [
    tags::SPECIFIC_CHARACTER_SET,
    tags::SOP_CLASS_UID,
    tags::SOP_INSTANCE_UID,
    tags::PATIENT_ID,
    tags::ISSUER_OF_PATIENT_ID,
    tags::STUDY_INSTANCE_UID,
    tags::SERIES_INSTANCE_UID,
];

fn ts(uid: &str, at: u64) -> Result<&'static TransferSyntax, Invalid> {
    TransferSyntaxRegistry
        .get(uid)
        .map_or_else(|| malformed("unknown transfer syntax", at), Ok)
}

fn decoder<R: Read>(r: R, ts: &TransferSyntax, at: u64) -> Result<DynStatefulDecoder<R>, Invalid> {
    DynStatefulDecoder::new_with_ts(r, ts, at)
        .map_or_else(|_| malformed("unsupported transfer syntax", at), Ok)
}

fn header<D: StatefulDecode>(dec: &mut D) -> Result<DataElementHeader, Invalid> {
    let at = dec.position();
    dec.decode_header()
        .map_or_else(|_| malformed("unreadable element header", at), Ok)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Frame {
    Sequence,
    Item,
}

/// A structural pass over a data set that keeps only the wanted top-level values.
struct Walk<'d, D> {
    dec: &'d mut D,
    end: u64,
    /// Top-level tags must ascend after the first and stay at or below the second.
    range: (Tag, Tag),
    implicit: bool,
    /// The walk ends after the top-level element with this tag, or after a later one.
    stop: Option<Tag>,
}

impl<'d, D: StatefulDecode> Walk<'d, D> {
    fn new(dec: &'d mut D, end: u64, range: (Tag, Tag), implicit: bool, stop: Option<Tag>) -> Self {
        Self {
            dec,
            end,
            range,
            implicit,
            stop,
        }
    }

    fn run(mut self, wanted: &[Tag], into: &mut InMemDicomObject) -> Result<(), Invalid> {
        let mut stack = Vec::new();
        let (mut last, max) = self.range;
        loop {
            let at = self.dec.position();
            if stack.is_empty() && self.stop.is_some_and(|s| last >= s) {
                return Ok(());
            }
            if at == self.end && stack.is_empty() {
                return Ok(());
            }
            if at >= self.end {
                return malformed("truncated", at);
            }
            let h = header(self.dec)?;
            let defined = h.len.get();
            match (h.tag, stack.last()) {
                (ITEM, Some(Frame::Sequence)) => match defined {
                    Some(n) => self.skip(n, at)?,
                    None => stack.push(Frame::Item),
                },
                (SEQUENCE_END, Some(Frame::Sequence)) | (ITEM_END, Some(Frame::Item))
                    if defined == Some(0) =>
                {
                    stack.pop();
                }
                (_, Some(Frame::Sequence)) => return malformed("sequence holds a non-item", at),
                (Tag(0xFFFE, _), _) => return malformed("misplaced item or delimiter", at),
                (tag, frame) => {
                    if frame.is_none() {
                        if tag <= last || tag > max {
                            return malformed("attributes out of order", at);
                        }
                        last = tag;
                    }
                    match defined {
                        None if self.container(&h) => stack.push(Frame::Sequence),
                        None => return malformed("undefined length", at),
                        Some(n) if frame.is_none() && wanted.contains(&tag) && h.vr != VR::SQ => {
                            if n > VALUE_MAX {
                                return malformed("identifying attribute is too long", at);
                            }
                            self.bound(n, at)?;
                            let v = self
                                .dec
                                .read_value_preserved(&h)
                                .map_or_else(|_| malformed("unreadable value", at), Ok)?;
                            into.put(DataElement::new(tag, h.vr, v));
                        }
                        Some(n) => self.skip(n, at)?,
                    }
                }
            }
            if stack.len() > DEPTH_MAX {
                return malformed("nesting is too deep", at);
            }
        }
    }

    fn container(&self, h: &DataElementHeader) -> bool {
        h.vr == VR::SQ || h.tag == tags::PIXEL_DATA || (self.implicit && h.vr == VR::UN)
    }

    fn bound(&self, n: u32, at: u64) -> Result<(), Invalid> {
        if self.dec.position() + u64::from(n) > self.end {
            return malformed("value beyond the end", at);
        }
        Ok(())
    }

    fn skip(&mut self, n: u32, at: u64) -> Result<(), Invalid> {
        self.bound(n, at)?;
        self.dec
            .skip_bytes(n)
            .map_or_else(|_| malformed("unreadable value", at), Ok)
    }
}
