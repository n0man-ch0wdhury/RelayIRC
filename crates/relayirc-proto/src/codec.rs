//! CRLF line framing with hard size limits.

use bytes::{Buf, BytesMut};
use tokio_util::codec::Decoder;

use crate::error::FrameError;

/// Maximum size of a message excluding tags, including the CRLF.
pub const MAX_BODY: usize = 512;
/// Maximum size of a whole line once `message-tags` is negotiated.
pub const MAX_TAGGED_LINE: usize = 4096;
/// How much of an oversized line is skipped before the peer is given up on.
pub const MAX_DISCARD: usize = 64 * 1024;

/// Size limits in bytes, each including the two-byte CRLF terminator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The whole line, tags included.
    pub line: usize,
    /// The line with its `@tags ` section removed.
    pub body: usize,
}

impl Limits {
    /// Plain RFC 1459: 512 bytes in total.
    pub const BASE: Self = Self {
        line: MAX_BODY,
        body: MAX_BODY,
    };
    /// After `message-tags`: 4096 bytes in total. The part after the tags is
    /// still held to 512, because it may be relayed to peers without the
    /// capability.
    pub const TAGGED: Self = Self {
        line: MAX_TAGGED_LINE,
        body: MAX_BODY,
    };
    /// For reading from a server: IRCv3 allows 8191 bytes of tags. The body
    /// allowance is generous so a lax server does not lose us messages.
    pub const FROM_SERVER: Self = Self {
        line: 16 * 1024,
        body: 8 * 1024,
    };

    /// Whether a line, given without its terminator, is within both limits.
    fn allows(&self, line: &[u8]) -> bool {
        let body = if line.first() == Some(&b'@') {
            line.iter()
                .position(|&b| b == b' ')
                .map_or(0, |space| line.len() - space - 1)
        } else {
            line.len()
        };
        line.len() + 2 <= self.line && body + 2 <= self.body
    }
}

/// One framed line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// A line within limits, without its terminator.
    Line(BytesMut),
    /// A line exceeded the limits and was skipped. The stream is still in sync.
    TooLong,
}

/// Splits a byte stream into lines. Never buffers more than one maximum-size
/// line plus a single read, whatever the peer sends.
#[derive(Debug)]
pub struct LineCodec {
    limits: Limits,
    /// Bytes already searched for a newline.
    scanned: usize,
    /// `Some(n)` while skipping an oversized line, `n` bytes of it so far.
    discarded: Option<usize>,
}

impl LineCodec {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            scanned: 0,
            discarded: None,
        }
    }

    pub fn set_limits(&mut self, limits: Limits) {
        self.limits = limits;
    }
}

impl Decoder for LineCodec {
    type Item = Frame;
    type Error = FrameError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Frame>, FrameError> {
        let newline = src
            .iter()
            .skip(self.scanned)
            .position(|&b| b == b'\n')
            .map(|i| i + self.scanned);

        let Some(end) = newline else {
            if let Some(skipped) = self.discarded.as_mut() {
                *skipped += src.len();
                src.clear();
            } else if src.len() > self.limits.line {
                self.discarded = Some(src.len());
                src.clear();
            }
            self.scanned = src.len();
            return match self.discarded {
                Some(n) if n > MAX_DISCARD => Err(FrameError::Unterminated),
                _ => Ok(None),
            };
        };

        self.scanned = 0;
        let mut line = src.split_to(end);
        src.advance(1);
        if self.discarded.take().is_some() {
            return Ok(Some(Frame::TooLong));
        }
        if line.last() == Some(&b'\r') {
            line.truncate(line.len() - 1);
        }
        Ok(Some(if self.limits.allows(&line) {
            Frame::Line(line)
        } else {
            Frame::TooLong
        }))
    }

    /// A partial line at end of stream is dropped: it may be truncated, and
    /// acting on half a command is worse than ignoring it.
    fn decode_eof(&mut self, src: &mut BytesMut) -> Result<Option<Frame>, FrameError> {
        let frame = self.decode(src)?;
        if frame.is_none() {
            src.clear();
            self.scanned = 0;
        }
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(s: &str) -> Option<Frame> {
        Some(Frame::Line(BytesMut::from(s)))
    }

    #[test]
    fn splits_on_crlf_and_bare_lf() {
        let mut codec = LineCodec::new(Limits::BASE);
        let mut buf = BytesMut::from("PING a\r\nPING b\nPING c");
        assert_eq!(codec.decode(&mut buf).unwrap(), line("PING a"));
        assert_eq!(codec.decode(&mut buf).unwrap(), line("PING b"));
        assert_eq!(codec.decode(&mut buf).unwrap(), None);
        buf.extend_from_slice(b"d\r\n");
        assert_eq!(codec.decode(&mut buf).unwrap(), line("PING cd"));
    }

    #[test]
    fn limit_is_512_including_crlf() {
        let mut codec = LineCodec::new(Limits::BASE);
        let exact = "x".repeat(510);
        let mut buf = BytesMut::from(format!("{exact}\r\n{exact}y\r\nPING ok\r\n").as_str());
        assert_eq!(codec.decode(&mut buf).unwrap(), line(&exact));
        assert_eq!(codec.decode(&mut buf).unwrap(), Some(Frame::TooLong));
        assert_eq!(codec.decode(&mut buf).unwrap(), line("PING ok"));
    }

    #[test]
    fn tagged_limit_is_4096_with_512_for_the_body() {
        let mut codec = LineCodec::new(Limits::TAGGED);
        let body = "x".repeat(510);
        let exact = format!("@{} {body}", "t".repeat(4094 - 512));
        assert_eq!(exact.len(), 4094);
        let mut buf = BytesMut::from(format!("{exact}\r\n").as_str());
        assert_eq!(codec.decode(&mut buf).unwrap(), line(&exact));

        let mut buf = BytesMut::from(format!("@t{}\r\n", &exact[1..]).as_str());
        assert_eq!(codec.decode(&mut buf).unwrap(), Some(Frame::TooLong));
        let mut buf = BytesMut::from(format!("@a=b {body}y\r\n").as_str());
        assert_eq!(codec.decode(&mut buf).unwrap(), Some(Frame::TooLong));
    }

    #[test]
    fn oversized_line_is_not_buffered_and_stream_resyncs() {
        let mut codec = LineCodec::new(Limits::BASE);
        let mut buf = BytesMut::new();
        for _ in 0..10 {
            buf.extend_from_slice(&[b'x'; 1000]);
            assert_eq!(codec.decode(&mut buf).unwrap(), None);
            assert!(buf.is_empty());
        }
        buf.extend_from_slice(b"tail\r\nPING ok\r\n");
        assert_eq!(codec.decode(&mut buf).unwrap(), Some(Frame::TooLong));
        assert_eq!(codec.decode(&mut buf).unwrap(), line("PING ok"));
    }

    #[test]
    fn endless_line_is_fatal() {
        let mut codec = LineCodec::new(Limits::BASE);
        let mut buf = BytesMut::from(vec![b'x'; MAX_DISCARD + 1].as_slice());
        assert!(codec.decode(&mut buf).is_err());
    }

    #[test]
    fn partial_line_at_eof_is_dropped() {
        let mut codec = LineCodec::new(Limits::BASE);
        let mut buf = BytesMut::from("PING a\r\nQUI");
        assert_eq!(codec.decode_eof(&mut buf).unwrap(), line("PING a"));
        assert_eq!(codec.decode_eof(&mut buf).unwrap(), None);
        assert!(buf.is_empty());
    }
}
