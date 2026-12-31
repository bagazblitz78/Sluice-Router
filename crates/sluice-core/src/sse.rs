//! Incremental, bounded frame decoders for SSE and NDJSON byte streams.
//! Input may be split anywhere, including inside a UTF-8 sequence.

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Frame {
    /// SSE event name; empty for NDJSON or unnamed events.
    pub event: String,
    pub data: String,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FrameError {
    #[error("stream frame exceeds {0} bytes")]
    TooLarge(usize),
    #[error("stream is not valid UTF-8")]
    Utf8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    Sse,
    Ndjson,
}

pub struct FrameDecoder {
    framing: Framing,
    max: usize,
    line: Vec<u8>,
    event: String,
    data: String,
    has_data: bool,
    skip_lf: bool,
}

impl FrameDecoder {
    pub fn new(framing: Framing, max: usize) -> Self {
        Self { framing, max, line: Vec::new(), event: String::new(), data: String::new(), has_data: false, skip_lf: false }
    }

    /// Feeds one network chunk, appending every completed frame to `out`.
    pub fn feed(&mut self, mut chunk: &[u8], out: &mut Vec<Frame>) -> Result<(), FrameError> {
        while !chunk.is_empty() {
            if self.skip_lf {
                self.skip_lf = false;
                if chunk[0] == b'\n' {
                    chunk = &chunk[1..];
                    continue;
                }
            }
            match chunk.iter().position(|&b| b == b'\n' || b == b'\r') {
                Some(i) => {
                    self.append(&chunk[..i])?;
                    self.skip_lf = chunk[i] == b'\r';
                    chunk = &chunk[i + 1..];
                    self.end_line(out)?;
                }
                None => {
                    self.append(chunk)?;
                    break;
                }
            }
        }
        Ok(())
    }

    /// Flushes a trailing frame that lacked a final terminator.
    pub fn finish(&mut self, out: &mut Vec<Frame>) -> Result<(), FrameError> {
        if !self.line.is_empty() {
            self.end_line(out)?;
        }
        self.dispatch(out);
        Ok(())
    }

    fn append(&mut self, b: &[u8]) -> Result<(), FrameError> {
        if self.line.len() + self.data.len() + b.len() > self.max {
            return Err(FrameError::TooLarge(self.max));
        }
        self.line.extend_from_slice(b);
        Ok(())
    }

    fn end_line(&mut self, out: &mut Vec<Frame>) -> Result<(), FrameError> {
        let line = std::str::from_utf8(&self.line).map_err(|_| FrameError::Utf8)?;
        match self.framing {
            Framing::Ndjson => {
                if !line.trim().is_empty() {
                    out.push(Frame { event: String::new(), data: line.to_string() });
                }
            }
            Framing::Sse => {
                if line.is_empty() {
                    self.line.clear();
                    self.dispatch(out);
                    return Ok(());
                }
                // Lines starting with ':' are comments (keepalives).
                let (field, value) = line.split_once(':').unwrap_or((line, ""));
                let value = value.strip_prefix(' ').unwrap_or(value);
                match field {
                    "data" => {
                        if self.has_data {
                            self.data.push('\n');
                        }
                        self.data.push_str(value);
                        self.has_data = true;
                    }
                    "event" => self.event = value.to_string(),
                    _ => {}
                }
            }
        }
        self.line.clear();
        Ok(())
    }

    fn dispatch(&mut self, out: &mut Vec<Frame>) {
        let event = std::mem::take(&mut self.event);
        let data = std::mem::take(&mut self.data);
        if std::mem::take(&mut self.has_data) {
            out.push(Frame { event, data });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn all(f: Framing, chunks: &[&[u8]]) -> Vec<Frame> {
        let mut d = FrameDecoder::new(f, 1 << 16);
        let mut out = vec![];
        for c in chunks {
            d.feed(c, &mut out).unwrap();
        }
        d.finish(&mut out).unwrap();
        out
    }

    #[test]
    fn handles_comments_names_multiline_and_crlf() {
        let f = all(Framing::Sse, &[b": keepalive\r\n\r\nevent: x\r\ndata: a\r\ndata: b\r\n\r\ndata:[DONE]\n\n"]);
        assert_eq!(f, vec![Frame { event: "x".into(), data: "a\nb".into() }, Frame { event: "".into(), data: "[DONE]".into() }]);
    }

    #[test]
    fn bounded() {
        let mut d = FrameDecoder::new(Framing::Sse, 16);
        assert_eq!(d.feed(&[b'a'; 17], &mut vec![]), Err(FrameError::TooLarge(16)));
    }

    #[test]
    fn rejects_invalid_utf8() {
        let mut d = FrameDecoder::new(Framing::Sse, 64);
        assert_eq!(d.feed(b"data: \xff\n", &mut vec![]), Err(FrameError::Utf8));
    }

    proptest! {
        /// Any fragmentation yields the same frames as one contiguous chunk.
        #[test]
        fn fragmentation_is_invisible(texts in proptest::collection::vec("[^\r\n]{0,20}", 1..6), cuts in proptest::collection::vec(0usize..400, 0..12), nd: bool) {
            let (framing, wire) = if nd {
                (Framing::Ndjson, texts.iter().map(|t| format!("{t}\n")).collect::<String>())
            } else {
                (Framing::Sse, texts.iter().map(|t| format!("event: é\ndata: {t}\n\n")).collect::<String>())
            };
            let b = wire.as_bytes();
            let mut cuts: Vec<usize> = cuts.into_iter().map(|c| c % (b.len() + 1)).collect();
            cuts.sort_unstable();
            let mut chunks = vec![];
            let mut at = 0;
            for c in cuts { chunks.push(&b[at..c]); at = c; }
            chunks.push(&b[at..]);
            prop_assert_eq!(all(framing, &chunks), all(framing, &[b]));
        }
    }
}
