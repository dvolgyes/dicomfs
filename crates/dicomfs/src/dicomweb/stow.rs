//! STOW-RS: the store of one instance as a `multipart/related` request to `{root}/studies`.
//!
//! The body streams from the file and has its exact length. A store fails with a timeout when
//! the server takes no data for one timeout period, or does not answer within one after the
//! body; a long upload that progresses does not time out. The outcome comes from the
//! status and the Store Instances Response. A 200 means stored, unless the response lists the
//! instance as failed, or lists stored instances without it; Orthanc answers 200 also when it
//! keeps an earlier copy. A 202 needs the instance among the stored ones. Failure reason 0111
//! (duplicate) is [`UploadError::Exists`]. The client follows no URL of the response.
//! A store refused with 401 is not sent again, because its file is read once; the token
//! command runs again for the next store.
//!
//! The multipart boundary comes from the random keys of the standard library hasher. Only
//! the framing depends on it, no security property.

use std::{collections::hash_map::RandomState, hash::BuildHasher, io, time::Duration};

use crate::domain::{BackendError, Item, Receipt, Source, Upload, UploadError};
use async_trait::async_trait;
use futures_util::stream;
use reqwest::{Body, StatusCode, header};
use serde_json::Value;
use tokio::{io::AsyncReadExt, sync::mpsc, time::timeout};

use crate::dicomweb::{DicomWeb, SEARCH, authorized};

const CHUNK: usize = 64 * 1024;
const DUPLICATE: u64 = 0x0111;
const FAILED: &str = "00081198";
const REFERENCED: &str = "00081199";
const SOP_INSTANCE: &str = "00081155";
const FAILURE: &str = "00081197";
const WARNING: &str = "00081196";

type Chunks = mpsc::Receiver<io::Result<Vec<u8>>>;

#[async_trait]
impl Upload for DicomWeb {
    async fn store(&self, file: &mut Source<'_>, item: &Item) -> Result<Receipt, UploadError> {
        let b = boundary();
        let head = format!("--{b}\r\nContent-Type: application/dicom\r\n\r\n").into_bytes();
        let tail = format!("\r\n--{b}--\r\n").into_bytes();
        let len = head.len() as u64 + item.len + tail.len() as u64;
        let (tx, rx) = mpsc::channel(4);
        let body = Body::wrap_stream(stream::unfold(rx, |mut rx: Chunks| async move {
            rx.recv().await.map(|c| (c, rx))
        }));
        let used = self.credential().await.map_err(backend)?;
        let mut post = self.stores.post(self.url(&["studies"]));
        if let Some(c) = &used {
            post = authorized(post, c);
        }
        let request = post
            .header(
                header::CONTENT_TYPE,
                format!(r#"multipart/related; type="application/dicom"; boundary={b}"#),
            )
            .header(header::ACCEPT, SEARCH)
            .header(header::CONTENT_LENGTH, len)
            .body(body)
            .send();
        tokio::pin!(request);
        let early = tokio::select! {
            r = &mut request => Some(r),
            p = pump(file, item.len, [head, tail], &tx, self.timeout) => {
                p?;
                None
            }
        };
        drop(tx);
        let r = match early {
            Some(r) => r,
            None => timeout(self.timeout, request)
                .await
                .map_err(|_| UploadError::Timeout)?,
        }
        .map_err(transport)?;
        let s = r.status();
        tracing::debug!(status = %s, "store");
        if s == StatusCode::UNAUTHORIZED
            && let Some(c) = &used
        {
            drop(self.renewed(c).await);
        }
        let body = match s {
            StatusCode::OK | StatusCode::ACCEPTED | StatusCode::CONFLICT => {
                timeout(self.timeout, self.body(r))
                    .await
                    .map_err(|_| UploadError::Timeout)?
                    .map_err(backend)?
            }
            _ => Vec::new(),
        };
        outcome(s, &body, item.key.instance.as_str())
    }
}

/// Sends `head`, `len` bytes of `file` and `tail` to the request body. Ends early without an
/// error when the request has ended; fails when the body takes no data within `wait`.
async fn pump(
    file: &mut Source<'_>,
    len: u64,
    [head, tail]: [Vec<u8>; 2],
    tx: &mpsc::Sender<io::Result<Vec<u8>>>,
    wait: Duration,
) -> Result<(), UploadError> {
    if !give(tx, head, wait).await? {
        return Ok(());
    }
    let mut left = len;
    while left > 0 {
        let mut buf = vec![0; usize::try_from(left).map_or(CHUNK, |l| l.min(CHUNK))];
        let n = file.read(&mut buf).await?;
        if n == 0 {
            return Err(UploadError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the file is shorter than validated",
            )));
        }
        buf.truncate(n);
        left -= n as u64;
        if !give(tx, buf, wait).await? {
            return Ok(());
        }
    }
    give(tx, tail, wait).await?;
    Ok(())
}

/// Hands one chunk to the request body; `false` when the request has ended.
async fn give(
    tx: &mpsc::Sender<io::Result<Vec<u8>>>,
    chunk: Vec<u8>,
    wait: Duration,
) -> Result<bool, UploadError> {
    timeout(wait, tx.send(Ok(chunk)))
        .await
        .map(|r| r.is_ok())
        .map_err(|_| UploadError::Timeout)
}

fn boundary() -> String {
    let s = RandomState::new();
    format!("dicomfs-{:016x}{:016x}", s.hash_one(1u8), s.hash_one(2u8))
}

/// The result of a store from the response status and body. Messages carry status codes and
/// reasons, never values of the response.
fn outcome(s: StatusCode, body: &[u8], uid: &str) -> Result<Receipt, UploadError> {
    let response = match serde_json::from_slice::<Value>(body) {
        Ok(Value::Array(mut a)) if a.len() == 1 => Some(a.remove(0)),
        Ok(v) => Some(v),
        Err(_) => None,
    };
    let response = response.as_ref();
    if let Some(f) = response.and_then(|v| find(v, FAILED, uid)) {
        return Err(match number(f, FAILURE) {
            Some(DUPLICATE) => UploadError::Exists,
            Some(r) => UploadError::Refused(format!("failure reason {r:04X}")),
            None => UploadError::Refused("failure without a reason".into()),
        });
    }
    match s {
        StatusCode::OK | StatusCode::ACCEPTED => {
            if let Some(i) = response.and_then(|v| find(v, REFERENCED, uid)) {
                return Ok(Receipt {
                    warnings: warnings(s, i),
                });
            }
            let others = response.is_some_and(|v| !items(v, REFERENCED).is_empty());
            if s == StatusCode::OK && !others {
                return Ok(Receipt::default());
            }
            Err(UploadError::Refused(
                "the server did not report the instance as stored".into(),
            ))
        }
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(UploadError::Unauthorized),
        StatusCode::PAYLOAD_TOO_LARGE => Err(UploadError::TooLarge),
        StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT => Err(UploadError::Timeout),
        s if s.is_server_error() || s == StatusCode::TOO_MANY_REQUESTS => {
            Err(UploadError::Unavailable(format!("HTTP status {s}")))
        }
        s if s.is_client_error() => Err(UploadError::Refused(format!("HTTP status {s}"))),
        s => Err(UploadError::Protocol(format!("unexpected HTTP status {s}"))),
    }
}

fn warnings(s: StatusCode, item: &Value) -> Vec<String> {
    let mut w: Vec<String> = number(item, WARNING)
        .map(|r| format!("warning reason {r:04X}"))
        .into_iter()
        .collect();
    if s == StatusCode::ACCEPTED && w.is_empty() {
        w.push(format!("HTTP status {s}"));
    }
    w
}

fn items<'a>(v: &'a Value, tag: &str) -> &'a [Value] {
    v.get(tag)
        .and_then(|e| e.get("Value"))
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn first<'a>(v: &'a Value, tag: &str) -> Option<&'a Value> {
    v.get(tag)?.get("Value")?.as_array()?.first()
}

fn find<'a>(v: &'a Value, tag: &str, uid: &str) -> Option<&'a Value> {
    items(v, tag).iter().find(|i| {
        first(i, SOP_INSTANCE)
            .and_then(Value::as_str)
            .is_some_and(|u| u.trim_end_matches(['\0', ' ']) == uid)
    })
}

fn number(v: &Value, tag: &str) -> Option<u64> {
    let f = first(v, tag)?;
    f.as_u64().or_else(|| f.as_str()?.trim().parse().ok())
}

fn transport(e: reqwest::Error) -> UploadError {
    let e = e.without_url();
    if e.is_timeout() {
        UploadError::Timeout
    } else {
        UploadError::Unavailable(e.to_string())
    }
}

fn backend(e: BackendError) -> UploadError {
    match e {
        BackendError::TooLarge => UploadError::Protocol("the store response is too large".into()),
        BackendError::Timeout => UploadError::Timeout,
        BackendError::Unavailable(m) => UploadError::Unavailable(m),
        e => UploadError::Protocol(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boundaries_differ_and_are_plain_tokens() {
        let (a, b) = (boundary(), boundary());
        assert_ne!(a, b);
        assert!(a.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'));
        assert!(a.len() <= 70, "RFC 2046 limit");
    }
}
