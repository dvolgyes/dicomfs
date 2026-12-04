//! C-STORE of one validated file.
//!
//! The association proposes only the SOP class of the file in the transfer syntax of the file,
//! and the data set after the file meta group is sent as it is: dicomfs does not transcode. A
//! server that does not accept this pair refuses the store. A kept association with the same
//! pair carries the store when one waits. The store is never sent twice, because the file is
//! read only once: when the server ends a kept association while the store starts, the store
//! fails. Each PDU write and the wait for the response have the configured timeout, so a long
//! store that progresses does not time out.
//!
//! Status 0000 is success and Bxxx success with a warning; 0111 (duplicate SOP instance) is
//! [`UploadError::Exists`], A7xx (out of resources) a temporary failure, any other status a
//! refusal.

use crate::domain::{BackendError, Item, Receipt, Source, Upload, UploadError};
use async_trait::async_trait;
use dicom_core::VR;
use dicom_dictionary_std::tags;
use dicom_ul::{ClientAssociationOptions, association::Error as UlError};
use tokio::io::AsyncReadExt;

use crate::dimse::{
    Dimse, MAX_PDU,
    pool::Key,
    wire::{self, C_STORE_RQ, C_STORE_RSP, Channel, element},
};

const DUPLICATE: u16 = 0x0111;

#[async_trait]
impl Upload for Dimse {
    async fn store(&self, file: &mut Source<'_>, item: &Item) -> Result<Receipt, UploadError> {
        let (class, syntax) = (item.class.as_str(), item.syntax.as_str());
        let key = Key::Store(item.class.clone(), item.syntax.clone());
        let mut ch = if let Some(ch) = self.pool.take(&key) {
            ch
        } else {
            let options =
                ClientAssociationOptions::new().with_presentation_context(class, vec![syntax]);
            match self.associate(options).await.map_err(upload)? {
                Ok(ch) => ch,
                Err(UlError::NoAcceptedPresentationContexts { .. }) => return Err(refused()),
                Err(e) => return Err(upload(wire::link(e))),
            }
        };
        let accepted = ch
            .context(class)
            .filter(|(_, ts)| ts.trim_end_matches('\0') == syntax)
            .map(|(pc, _)| pc);
        let Some(pc) = accepted else {
            ch.close(true).await;
            return Err(refused());
        };
        let r = send(&mut ch, pc, file, item).await;
        self.end(key, ch, r.is_ok()).await;
        let receipt = outcome(r.map_err(upload)?)?;
        self.classes
            .remember([(item.key.instance.clone(), item.class.clone())]);
        Ok(receipt)
    }
}

/// Sends the C-STORE request on `pc` and returns the status of its response.
async fn send(
    ch: &mut Channel,
    pc: u8,
    file: &mut Source<'_>,
    item: &Item,
) -> Result<u16, BackendError> {
    let class = item.class.as_str();
    skip(file, item.data_offset).await?;
    let command = wire::command(
        C_STORE_RQ,
        class,
        true,
        [
            element(tags::MESSAGE_ID, VR::US, ch.message_id()),
            element(tags::PRIORITY, VR::US, 0_u16),
            element(
                tags::AFFECTED_SOP_INSTANCE_UID,
                VR::UI,
                item.key.instance.as_str(),
            ),
        ],
    )?;
    ch.send(pc, command, None).await?;
    let len = item.len.checked_sub(item.data_offset).ok_or_else(|| {
        BackendError::Protocol("the data set starts after the end of the file".into())
    })?;
    ch.send_data(pc, file, len, MAX_PDU).await?;
    let c = ch.command().await?;
    if c.field()? != C_STORE_RSP || c.pc != pc {
        return Err(BackendError::Protocol(
            "the server answered a C-STORE with another message".into(),
        ));
    }
    let status = c.status()?;
    tracing::debug!(status = format_args!("{status:04X}"), "C-STORE");
    Ok(status)
}

/// Reads past the first `n` bytes of `file`.
async fn skip(file: &mut Source<'_>, n: u64) -> Result<(), BackendError> {
    let skipped = tokio::io::copy(&mut file.take(n), &mut tokio::io::sink()).await?;
    if skipped < n {
        return Err(BackendError::Io(std::io::ErrorKind::UnexpectedEof.into()));
    }
    Ok(())
}

fn outcome(status: u16) -> Result<Receipt, UploadError> {
    match status {
        0x0000 => Ok(Receipt::default()),
        0xB000..=0xBFFF => Ok(Receipt {
            warnings: vec![format!("warning status {status:04X}")],
        }),
        DUPLICATE => Err(UploadError::Exists),
        0xA700..=0xA7FF => Err(UploadError::Unavailable(format!(
            "the server is out of resources (status {status:04X})"
        ))),
        s => Err(UploadError::Refused(format!(
            "C-STORE failed with status {s:04X}"
        ))),
    }
}

fn refused() -> UploadError {
    UploadError::Refused(
        "the server does not accept this SOP class in the transfer syntax of the file".into(),
    )
}

fn upload(e: BackendError) -> UploadError {
    match e {
        BackendError::Timeout => UploadError::Timeout,
        BackendError::Unauthorized => UploadError::Unauthorized,
        BackendError::Unavailable(m) => UploadError::Unavailable(m),
        BackendError::Io(e) => UploadError::Io(e),
        BackendError::Protocol(m) => UploadError::Protocol(m),
        e @ (BackendError::NotFound | BackendError::TooLarge) => {
            UploadError::Protocol(e.to_string())
        }
    }
}
