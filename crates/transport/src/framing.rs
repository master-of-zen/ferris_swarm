//! Unidirectional length-prefixed framing for `POST /v1/chunks/encode` `200 OK` responses.
//!
//! Wire layout (`application/vnd.ferris-swarm.encode-stream-v1`):
//! `[length: u32 BE (1 + payload.len())][tag: u8][payload]`

use bytes::{Buf, BufMut, Bytes, BytesMut};
use ferris_swarm_domain::{ChunkFailureReceipt, ChunkProgress, ChunkReceipt, DomainError};

/// Content-Type header for framed chunk encode response streams.
pub const ENCODE_STREAM_CONTENT_TYPE: &str = "application/vnd.ferris-swarm.encode-stream-v1";

/// Maximum payload bytes for JSON metadata frames (`Progress`, `Receipt`, `Error`).
pub const MAX_JSON_FRAME_BYTES: usize = 128 * 1024;

/// Maximum payload bytes for raw encoded `.mkv` `PayloadChunk` slices.
pub const MAX_PAYLOAD_CHUNK_BYTES: usize = 64 * 1024;

const TAG_PROGRESS: u8 = 0x01;
const TAG_RECEIPT: u8 = 0x02;
const TAG_PAYLOAD_CHUNK: u8 = 0x03;
const TAG_ERROR: u8 = 0x04;

/// Single frame carried inside a `200 OK` `POST /v1/chunks/encode` response stream.
#[derive(Debug, Clone)]
pub enum EncodeFrame {
    Progress(ChunkProgress),
    Receipt(ChunkReceipt),
    PayloadChunk(Bytes),
    Error(ChunkFailureReceipt),
}

/// Serializes an [`EncodeFrame`] into `[len: u32 BE][tag: u8][payload]`.
pub fn encode_frame(frame: &EncodeFrame) -> Result<Bytes, DomainError> {
    let (tag, payload_bytes): (u8, Vec<u8>) = match frame {
        EncodeFrame::Progress(p) => (
            TAG_PROGRESS,
            serde_json::to_vec(p)
                .map_err(|e| DomainError::Transport(format!("encode progress frame: {e}")))?,
        ),
        EncodeFrame::Receipt(r) => (
            TAG_RECEIPT,
            serde_json::to_vec(r)
                .map_err(|e| DomainError::Transport(format!("encode receipt frame: {e}")))?,
        ),
        EncodeFrame::PayloadChunk(bytes) => {
            if bytes.len() > MAX_PAYLOAD_CHUNK_BYTES {
                return Err(DomainError::Transport(format!(
                    "payload chunk {} exceeds max {}",
                    bytes.len(),
                    MAX_PAYLOAD_CHUNK_BYTES
                )));
            }
            let frame_len = (1 + bytes.len()) as u32;
            let mut out = BytesMut::with_capacity(4 + frame_len as usize);
            out.put_u32(frame_len);
            out.put_u8(TAG_PAYLOAD_CHUNK);
            out.extend_from_slice(bytes);
            return Ok(out.freeze());
        },
        EncodeFrame::Error(err) => (
            TAG_ERROR,
            serde_json::to_vec(err)
                .map_err(|e| DomainError::Transport(format!("encode error frame: {e}")))?,
        ),
    };

    if payload_bytes.len() > MAX_JSON_FRAME_BYTES {
        return Err(DomainError::Transport(format!(
            "json frame {} exceeds max {}",
            payload_bytes.len(),
            MAX_JSON_FRAME_BYTES
        )));
    }

    let frame_len = (1 + payload_bytes.len()) as u32;
    let mut out = BytesMut::with_capacity(4 + frame_len as usize);
    out.put_u32(frame_len);
    out.put_u8(tag);
    out.extend_from_slice(&payload_bytes);
    Ok(out.freeze())
}

/// Incremental streaming decoder for `[len: u32 BE][tag: u8][payload]` frames.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: BytesMut,
}

impl FrameDecoder {
    /// Creates a new empty decoder.
    pub fn new() -> Self {
        Self {
            buf: BytesMut::with_capacity(MAX_PAYLOAD_CHUNK_BYTES + 16),
        }
    }

    /// Appends newly received network bytes into the internal decode buffer.
    pub fn push(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    /// Attempts to decode the next complete frame from the buffer.
    pub fn next_frame(&mut self) -> Result<Option<EncodeFrame>, DomainError> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let frame_len =
            u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
        if frame_len == 0 {
            return Err(DomainError::Transport(
                "received zero-length response frame".into(),
            ));
        }
        let max_allowed = 1 + MAX_JSON_FRAME_BYTES.max(MAX_PAYLOAD_CHUNK_BYTES);
        if frame_len > max_allowed {
            return Err(DomainError::Transport(format!(
                "response frame length {frame_len} exceeds cap {max_allowed}"
            )));
        }
        if self.buf.len() < 4 + frame_len {
            return Ok(None);
        }

        self.buf.advance(4);
        let mut body = self.buf.split_to(frame_len);
        let tag = body.get_u8();

        match tag {
            TAG_PROGRESS => {
                if body.len() > MAX_JSON_FRAME_BYTES {
                    return Err(DomainError::Transport("progress frame too large".into()));
                }
                let p: ChunkProgress = serde_json::from_slice(&body)
                    .map_err(|e| DomainError::Transport(format!("invalid progress JSON: {e}")))?;
                Ok(Some(EncodeFrame::Progress(p)))
            },
            TAG_RECEIPT => {
                if body.len() > MAX_JSON_FRAME_BYTES {
                    return Err(DomainError::Transport("receipt frame too large".into()));
                }
                let r: ChunkReceipt = serde_json::from_slice(&body)
                    .map_err(|e| DomainError::Transport(format!("invalid receipt JSON: {e}")))?;
                Ok(Some(EncodeFrame::Receipt(r)))
            },
            TAG_PAYLOAD_CHUNK => {
                if body.len() > MAX_PAYLOAD_CHUNK_BYTES {
                    return Err(DomainError::Transport(
                        "payload chunk frame too large".into(),
                    ));
                }
                Ok(Some(EncodeFrame::PayloadChunk(body.freeze())))
            },
            TAG_ERROR => {
                if body.len() > MAX_JSON_FRAME_BYTES {
                    return Err(DomainError::Transport("error frame too large".into()));
                }
                let err: ChunkFailureReceipt = serde_json::from_slice(&body)
                    .map_err(|e| DomainError::Transport(format!("invalid error JSON: {e}")))?;
                Ok(Some(EncodeFrame::Error(err)))
            },
            other => Err(DomainError::Transport(format!(
                "unknown response frame tag 0x{other:02x}"
            ))),
        }
    }

    /// Returns `true` if unparsed trailing bytes remain at EOF.
    pub fn has_trailing_bytes(&self) -> bool {
        !self.buf.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_round_trip_across_split_network_reads() {
        let f1 = encode_frame(&EncodeFrame::Progress(ChunkProgress {
            frame: 12,
            out_time_us: 500_000,
            fps: 42.5,
            speed: 1.75,
        }))
        .expect("encode f1");
        let f2 = encode_frame(&EncodeFrame::PayloadChunk(Bytes::from_static(b"mkv-bytes")))
            .expect("encode f2");

        let mut combined = Vec::new();
        combined.extend_from_slice(&f1);
        combined.extend_from_slice(&f2);

        let mut dec = FrameDecoder::new();
        let mut decoded = Vec::new();
        for b in combined.chunks(3) {
            dec.push(b);
            while let Some(frame) = dec.next_frame().expect("decode") {
                decoded.push(frame);
            }
        }
        assert!(!dec.has_trailing_bytes());
        assert_eq!(decoded.len(), 2);
        assert!(matches!(decoded[0], EncodeFrame::Progress(_)));
        assert!(matches!(decoded[1], EncodeFrame::PayloadChunk(_)));
    }
}
