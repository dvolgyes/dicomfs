//! SOP classes of instances that dicomfs has listed or stored, so that a retrieve needs no
//! C-FIND for the class. The memory is a hint: a retrieve that fails with a remembered class
//! queries the class again.

use std::{
    collections::HashMap,
    pin::Pin,
    sync::Mutex,
    task::{Context, Poll},
};

use crate::domain::{Sink, Uid};
use tokio::io::AsyncWrite;

/// Most remembered instances; the memory is cleared when it is full.
const CAPACITY: usize = 1 << 14;

#[derive(Debug, Default)]
pub(crate) struct Classes(Mutex<HashMap<Uid, Uid>>);

impl Classes {
    pub(crate) fn get(&self, instance: &Uid) -> Option<Uid> {
        self.map().get(instance).cloned()
    }

    pub(crate) fn remember(&self, entries: impl IntoIterator<Item = (Uid, Uid)>) {
        let mut m = self.map();
        for (instance, class) in entries {
            if m.len() >= CAPACITY && !m.contains_key(&instance) {
                m.clear();
            }
            m.insert(instance, class);
        }
    }

    pub(crate) fn forget(&self, instance: &Uid) {
        self.map().remove(instance);
    }

    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<Uid, Uid>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A sink that counts the bytes written to it.
pub(crate) struct Counted<'a, 'b> {
    inner: &'a mut Sink<'b>,
    pub(crate) written: u64,
}

impl<'a, 'b> Counted<'a, 'b> {
    pub(crate) fn new(inner: &'a mut Sink<'b>) -> Self {
        Self { inner, written: 0 }
    }
}

impl AsyncWrite for Counted<'_, '_> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let r = Pin::new(&mut *self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = r {
            self.written += n as u64;
        }
        r
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt;

    use super::*;

    fn uid(n: usize) -> Uid {
        Uid::parse(&format!("1.2.{n}")).expect("UID")
    }

    #[test]
    fn classes_are_remembered_forgotten_and_bounded() {
        let c = Classes::default();
        c.remember([(uid(1), uid(10))]);
        assert_eq!(c.get(&uid(1)), Some(uid(10)));
        c.remember([(uid(1), uid(11))]);
        assert_eq!(c.get(&uid(1)), Some(uid(11)));
        c.forget(&uid(1));
        assert_eq!(c.get(&uid(1)), None);

        c.remember((0..CAPACITY).map(|i| (uid(i), uid(7))));
        c.remember([(uid(5), uid(8))]);
        assert_eq!(
            c.get(&uid(CAPACITY - 1)),
            Some(uid(7)),
            "a known key adds nothing"
        );
        c.remember([(uid(CAPACITY), uid(7))]);
        assert_eq!(c.get(&uid(0)), None, "full: cleared");
        assert_eq!(c.get(&uid(CAPACITY)), Some(uid(7)));
    }

    #[tokio::test]
    async fn counted_counts_written_bytes() {
        let mut out = Vec::new();
        let sink: &mut Sink<'_> = &mut out;
        let mut c = Counted::new(sink);
        c.write_all(b"abc").await.expect("write");
        c.write_all(b"de").await.expect("write");
        assert_eq!(c.written, 5);
        assert_eq!(out, b"abcde");
    }
}
