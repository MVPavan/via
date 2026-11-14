//! MCP stdio framing (spec `docs/specs/mcp.md` §2.1): newline-delimited
//! lines on stdin, each complete within a bound of its first byte and at
//! most C1's request size.

use std::{io, time::Duration};

use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt},
    time::{Instant, timeout_at},
};

/// A line's first byte to its LF (§2.1).
pub(super) const COMPLETE_WITHIN: Duration = Duration::from_secs(10);

/// The longest line, its LF included: C1's request bound (C1 §1).
pub(super) const MAX_LINE: usize = via_core::REQUEST_LINE_MAX;

/// The two framing bounds: the constants, or in test builds a lowered
/// completion bound (`VIA_TEST_MCP_FRAME_MS`).
#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub(super) complete_within: Duration,
    pub(super) max_line: usize,
}

impl Limits {
    pub(super) fn get() -> Self {
        let limits = Self {
            complete_within: COMPLETE_WITHIN,
            max_line: MAX_LINE,
        };
        #[cfg(feature = "test-failpoints")]
        if let Some(ms) = std::env::var("VIA_TEST_MCP_FRAME_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
        {
            return Self {
                complete_within: Duration::from_millis(ms),
                ..limits
            };
        }
        limits
    }
}

/// What one read from stdin produced.
#[derive(Debug)]
pub(super) enum Frame {
    /// A whole line, without its LF.
    Line(Vec<u8>),
    /// A line past `max_line` whose LF arrived in time: it was discarded
    /// up to its LF; serving continues.
    TooLong,
    /// A line not complete within `complete_within` of its first byte
    /// (stalled, or oversized without its LF in time): it cannot be
    /// resynchronized.
    Stalled,
    /// End of stdin; a partial line before it is dropped.
    Eof,
}

/// Reads one frame. An idle stdin waits with no deadline; from the line's
/// first byte the whole line, LF included, has `complete_within`, also
/// while an oversized line is being discarded. Cancel-safe only by ending
/// the reader: a cancelled read loses the bytes already taken.
pub(super) async fn read<R: AsyncBufRead + Unpin>(
    read: &mut R,
    limits: Limits,
) -> io::Result<Frame> {
    if read.fill_buf().await?.is_empty() {
        return Ok(Frame::Eof);
    }
    let deadline = Instant::now() + limits.complete_within;
    let rest = async {
        let mut line = Vec::new();
        let mut oversized = false;
        loop {
            let available = read.fill_buf().await?;
            if available.is_empty() {
                return Ok(Frame::Eof);
            }
            let (take, done) = match available.iter().position(|byte| *byte == b'\n') {
                Some(at) => (at + 1, true),
                None => (available.len(), false),
            };
            if !oversized {
                if line.len() + take > limits.max_line {
                    // Discarded from here to its LF; nothing more is kept.
                    oversized = true;
                    line = Vec::new();
                } else {
                    line.extend_from_slice(&available[..take]);
                }
            }
            read.consume(take);
            if done {
                if oversized {
                    return Ok(Frame::TooLong);
                }
                line.pop();
                return Ok(Frame::Line(line));
            }
        }
    };
    timeout_at(deadline, rest)
        .await
        .unwrap_or(Ok(Frame::Stalled))
}
