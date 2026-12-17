//! Incremental server-sent events decoder (M0 finding 6: no crate needed).

use futures_util::StreamExt;
use manifatura_core::{Abort, StreamEvent};
use tokio::sync::mpsc;

/// Maximum buffered bytes for a single SSE event before the stream fails.
pub(crate) const MAX_EVENT_BYTES: usize = 16 * 1024 * 1024;

pub(crate) struct Sse {
    buf: Vec<u8>,
    max_bytes: usize,
}

impl Default for Sse {
    fn default() -> Self {
        Self::with_limit(MAX_EVENT_BYTES)
    }
}

/// One decoded event's `data:` lines. Event names are ignored.
pub(crate) struct SseEvent {
    pub data: String,
}

impl Sse {
    pub fn with_limit(max_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            max_bytes,
        }
    }

    pub fn push(&mut self, mut chunk: &[u8], out: &mut Vec<SseEvent>) -> Result<(), usize> {
        while !chunk.is_empty() {
            let take = self
                .max_bytes
                .saturating_sub(self.buf.len())
                .max(1)
                .min(chunk.len());
            self.buf.extend_from_slice(&chunk[..take]);
            chunk = &chunk[take..];

            let mut start = 0;
            while let Some((end, delim)) = find_event_end(&self.buf[start..]) {
                if end + delim > self.max_bytes {
                    self.buf.clear();
                    return Err(self.max_bytes);
                }
                let raw = &self.buf[start..start + end];
                start += end + delim;
                let text = String::from_utf8_lossy(raw);
                let mut data = String::new();
                for line in text.lines() {
                    if let Some(v) = line.strip_prefix("data:") {
                        if !data.is_empty() {
                            data.push('\n');
                        }
                        data.push_str(v.strip_prefix(' ').unwrap_or(v));
                    }
                }
                if !data.is_empty() {
                    out.push(SseEvent { data });
                }
            }
            self.buf.drain(..start);
            if self.buf.len() > self.max_bytes {
                self.buf.clear();
                return Err(self.max_bytes);
            }
        }
        Ok(())
    }
}

fn find_event_end(b: &[u8]) -> Option<(usize, usize)> {
    (0..b.len()).find_map(|i| {
        if b[i..].starts_with(b"\n\n") {
            Some((i, 2))
        } else if b[i..].starts_with(b"\r\n\r\n") {
            Some((i, 4))
        } else {
            None
        }
    })
}

pub(crate) enum ReadEnd {
    /// The body ended.
    Eof,
    Aborted,
    /// The handler asked to stop (e.g. `[DONE]`).
    Stopped,
    Network(String),
    /// The consumer dropped the stream.
    Closed,
}

/// Feeds a response body through the decoder, calling `on_event` for each event until it
/// returns `false`, the body ends, or the turn is aborted. Events the handler pushes are
/// forwarded to `tx` after every network chunk.
pub(crate) async fn read(
    resp: reqwest::Response,
    abort: &Abort,
    tx: &mpsc::Sender<StreamEvent>,
    mut on_event: impl FnMut(SseEvent, &mut Vec<StreamEvent>) -> bool,
) -> ReadEnd {
    let mut forward = Vec::new();
    let mut body = resp.bytes_stream();
    let mut sse = Sse::default();
    let mut events = Vec::new();
    loop {
        let chunk = tokio::select! {
            c = body.next() => c,
            _ = abort.aborted() => return ReadEnd::Aborted,
        };
        match chunk {
            None => return ReadEnd::Eof,
            Some(Err(e)) => return ReadEnd::Network(crate::http::error_chain(&e)),
            Some(Ok(bytes)) => {
                if let Err(limit) = sse.push(&bytes, &mut events) {
                    return ReadEnd::Network(format!("SSE event exceeded {limit} bytes"));
                }
                let mut stop = false;
                for e in events.drain(..) {
                    if !on_event(e, &mut forward) {
                        stop = true;
                        break;
                    }
                }
                for e in forward.drain(..) {
                    if tx.send(e).await.is_err() {
                        return ReadEnd::Closed;
                    }
                }
                if stop {
                    return ReadEnd::Stopped;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_at_any_byte_and_both_delimiters() {
        let input = "event: a\ndata: {\"x\"\ndata: :1}\n\ndata: [DONE]\r\n\r\n";
        let mut sse = Sse::default();
        let mut out = Vec::new();
        for b in input.bytes() {
            sse.push(&[b], &mut out).unwrap();
        }
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].data, "{\"x\"\n:1}");
        assert_eq!(out[1].data, "[DONE]");
    }

    #[test]
    fn rejects_unterminated_and_oversized_events_without_unbounded_growth() {
        let mut sse = Sse::with_limit(16);
        let mut out = Vec::new();
        // Many small events in one large chunk still succeed.
        let repeated = "data: ok\n\n".repeat(10);
        sse.push(repeated.as_bytes(), &mut out).unwrap();
        assert_eq!(out.len(), 10);
        out.clear();

        // An unterminated stream exceeding the limit fails and clears the buffer.
        let big = vec![b'a'; 1024];
        assert_eq!(sse.push(&big, &mut out), Err(16));
        assert!(sse.buf.is_empty());

        // A single terminated event larger than the limit also fails.
        assert_eq!(sse.push(b"data: 0123456789abcdef\n\n", &mut out), Err(16));
        assert!(sse.buf.is_empty());

        // An exact-limit CRLF event split across chunks succeeds.
        let exact = b"data: 012345\r\n\r\n";
        assert_eq!(exact.len(), 16);
        for b in exact {
            sse.push(&[*b], &mut out).unwrap();
        }
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].data, "012345");
    }
}
