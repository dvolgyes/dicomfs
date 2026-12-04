//! Incremental parser of `multipart/related` bodies (RFC 2046), for WADO-RS retrieve.
//!
//! The parser keeps at most one delimiter length of body data, plus one bounded header
//! section, so a part of any size streams through in constant memory.

use memchr::memmem::Finder;

/// Most bytes of a preamble or of one part header section.
const MAX_HEADER: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum MultipartError {
    #[error("the multipart body ended before its closing delimiter")]
    Truncated,
    #[error("a multipart preamble or header section is longer than {MAX_HEADER} bytes")]
    HeaderTooLarge,
    #[error("malformed multipart body: {0}")]
    Malformed(&'static str),
}

/// What the parser found next.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// A part begins. Holds its header section, one header per line.
    Part(String),
    /// Body bytes of the current part, in order.
    Body(Vec<u8>),
    /// The closing delimiter. Later input is ignored.
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Preamble,
    Delimiter,
    Headers,
    Body,
    Done,
}

#[derive(Debug)]
pub(crate) struct Parser {
    /// `CRLF--boundary`. The first delimiter has no CRLF before it, so the buffer starts
    /// with one.
    delim: Finder<'static>,
    headers_end: Finder<'static>,
    buf: Vec<u8>,
    state: State,
}

impl Parser {
    pub(crate) fn new(boundary: &str) -> Self {
        Self {
            delim: Finder::new(format!("\r\n--{boundary}").as_bytes()).into_owned(),
            headers_end: Finder::new(b"\r\n\r\n").into_owned(),
            buf: b"\r\n".to_vec(),
            state: State::Preamble,
        }
    }

    pub(crate) fn feed(&mut self, chunk: &[u8]) {
        if self.state != State::Done {
            self.buf.extend_from_slice(chunk);
        }
    }

    /// The next event from the bytes fed so far, or `None` when more input is needed.
    pub(crate) fn next(&mut self) -> Result<Option<Event>, MultipartError> {
        loop {
            match self.state {
                State::Preamble => {
                    let Some(i) = self.delim.find(&self.buf) else {
                        return self.need(MAX_HEADER).map(|()| None);
                    };
                    self.buf.drain(..i + self.delim.needle().len());
                    self.state = State::Delimiter;
                }
                State::Delimiter => {
                    if self.buf.len() < 2 {
                        return Ok(None);
                    }
                    if self.buf.starts_with(b"--") {
                        self.state = State::Done;
                        self.buf = Vec::new();
                        return Ok(Some(Event::End));
                    }
                    let padding = self
                        .buf
                        .iter()
                        .take_while(|&&b| b == b' ' || b == b'\t')
                        .count();
                    if self.buf.len() < padding + 2 {
                        return self.need(MAX_HEADER).map(|()| None);
                    }
                    if &self.buf[padding..padding + 2] != b"\r\n" {
                        return Err(MultipartError::Malformed("text after a delimiter"));
                    }
                    self.buf.drain(..padding);
                    self.state = State::Headers;
                }
                State::Headers => {
                    let Some(i) = self.headers_end.find(&self.buf) else {
                        return self.need(MAX_HEADER).map(|()| None);
                    };
                    let headers = String::from_utf8_lossy(&self.buf[2..i.max(2)]).into_owned();
                    self.buf.drain(..i + 4);
                    self.state = State::Body;
                    return Ok(Some(Event::Part(headers)));
                }
                State::Body => {
                    if let Some(i) = self.delim.find(&self.buf) {
                        let rest = self.buf.split_off(i);
                        let body = std::mem::replace(&mut self.buf, rest);
                        self.state = State::Preamble;
                        if !body.is_empty() {
                            return Ok(Some(Event::Body(body)));
                        }
                        continue;
                    }
                    let keep = self.delim.needle().len() - 1;
                    if self.buf.len() <= keep {
                        return Ok(None);
                    }
                    let rest = self.buf.split_off(self.buf.len() - keep);
                    return Ok(Some(Event::Body(std::mem::replace(&mut self.buf, rest))));
                }
                State::Done => return Ok(None),
            }
        }
    }

    /// Checks the end of input: the closing delimiter must have been seen.
    pub(crate) fn finish(&self) -> Result<(), MultipartError> {
        match self.state {
            State::Done => Ok(()),
            _ => Err(MultipartError::Truncated),
        }
    }

    fn need(&self, max: usize) -> Result<(), MultipartError> {
        if self.buf.len() > max {
            return Err(MultipartError::HeaderTooLarge);
        }
        Ok(())
    }
}

/// The boundary of a `multipart/related` content type, or `None` for another type.
pub(crate) fn boundary(content_type: &str) -> Option<String> {
    let mut parts = content_type.split(';').map(str::trim);
    let media = parts.next()?;
    if !media.eq_ignore_ascii_case("multipart/related") {
        return None;
    }
    parts.find_map(|p| {
        let (name, value) = p.split_once('=')?;
        if !name.trim().eq_ignore_ascii_case("boundary") {
            return None;
        }
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(value);
        (!value.is_empty() && value.len() <= 70).then(|| value.to_owned())
    })
}

/// The value of header `name` in a header section, ignoring case.
pub(crate) fn header<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    headers.lines().find_map(|l| {
        let (n, v) = l.split_once(':')?;
        n.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// The parts of `body`, fed in chunks of the given sizes (cycled), as (headers, body) pairs.
    fn parse(
        body: &[u8],
        boundary: &str,
        sizes: &[usize],
    ) -> Result<Vec<(String, Vec<u8>)>, MultipartError> {
        let mut p = Parser::new(boundary);
        let mut parts: Vec<(String, Vec<u8>)> = Vec::new();
        let mut rest = body;
        let mut sizes = sizes.iter().copied().cycle();
        loop {
            let n = sizes
                .next()
                .unwrap_or(rest.len())
                .clamp(1, rest.len().max(1));
            let (chunk, tail) = rest.split_at(n.min(rest.len()));
            p.feed(chunk);
            rest = tail;
            while let Some(e) = p.next()? {
                match e {
                    Event::Part(h) => parts.push((h, Vec::new())),
                    Event::Body(b) => parts.last_mut().expect("a part").1.extend(b),
                    Event::End => {}
                }
            }
            if rest.is_empty() {
                break;
            }
        }
        p.finish()?;
        Ok(parts)
    }

    fn body(boundary: &str, parts: &[&[u8]]) -> Vec<u8> {
        let mut out = b"preamble text\r\n".to_vec();
        for p in parts {
            out.extend(
                format!("--{boundary}\r\nContent-Type: application/dicom\r\n\r\n").as_bytes(),
            );
            out.extend(*p);
            out.extend(b"\r\n");
        }
        out.extend(format!("--{boundary}--\r\nepilogue").as_bytes());
        out
    }

    #[test]
    fn reads_parts_and_headers() {
        let b = body("xyz", &[b"first", b"\r\n--xy not a delimiter"]);
        let parts = parse(&b, "xyz", &[usize::MAX]).expect("valid");
        assert_eq!(parts.len(), 2);
        assert_eq!(
            header(&parts[0].0, "content-type"),
            Some("application/dicom")
        );
        assert_eq!(parts[0].1, b"first");
        assert_eq!(parts[1].1, b"\r\n--xy not a delimiter");
    }

    #[test]
    fn accepts_a_body_without_preamble_or_headers() {
        let b = b"--b\r\n\r\ndata\r\n--b  \t\r\n\r\n\r\n--b--";
        let parts = parse(b, "b", &[1]).expect("valid");
        assert_eq!(
            parts,
            [
                (String::new(), b"data".to_vec()),
                (String::new(), Vec::new())
            ]
        );
    }

    #[test]
    fn rejects_truncated_and_malformed_bodies() {
        let b = body("b", &[b"data"]);
        let cut = &b[..b.len() - "--\r\nepilogue".len()];
        assert_eq!(parse(cut, "b", &[3]), Err(MultipartError::Truncated));
        assert_eq!(
            parse(b"no delimiter at all", "b", &[4]),
            Err(MultipartError::Truncated)
        );
        assert!(matches!(
            parse(b"--bX\r\n\r\n", "b", &[100]),
            Err(MultipartError::Malformed(_))
        ));
        let long = [b"--b\r\n".as_slice(), &vec![b'h'; MAX_HEADER + 10]].concat();
        assert_eq!(
            parse(&long, "b", &[1000]),
            Err(MultipartError::HeaderTooLarge)
        );
        assert_eq!(
            parse(&vec![b'p'; MAX_HEADER + 10], "b", &[1000]),
            Err(MultipartError::HeaderTooLarge)
        );
    }

    #[test]
    fn finds_the_boundary_parameter() {
        let ct = "multipart/related; type=\"application/dicom\"; boundary=\"a b\"";
        assert_eq!(boundary(ct).as_deref(), Some("a b"));
        assert_eq!(
            boundary("Multipart/Related;BOUNDARY=x").as_deref(),
            Some("x")
        );
        assert_eq!(boundary("application/dicom; boundary=x"), None);
        assert_eq!(boundary("multipart/related; type=x"), None);
        assert_eq!(boundary("multipart/related; boundary=\"\""), None);
    }

    proptest! {
        #[test]
        fn chunking_does_not_change_the_result(
            data in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..300), 1..4),
            sizes in prop::collection::vec(1usize..64, 1..8),
        ) {
            let refs: Vec<&[u8]> = data.iter().map(Vec::as_slice).collect();
            let b = body("Zq9", &refs);
            let parts = parse(&b, "Zq9", &sizes).expect("valid");
            let bodies: Vec<Vec<u8>> = parts.into_iter().map(|p| p.1).collect();
            prop_assert_eq!(bodies, data);
        }
    }
}
