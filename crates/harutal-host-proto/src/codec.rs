//! Bounded NDJSON JSON-RPC 2.0 framing over `AsyncRead + AsyncWrite`.
//!
//! Readers enforce `AsyncReadExt::take(max_frame_bytes + 1)` *before* buffering a line so a peer
//! cannot cause unbounded allocation before the size check runs (ADR 0051).

use std::sync::atomic::{AtomicU64, Ordering};

use secrecy::zeroize::Zeroizing;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader,
};

use crate::error::HostError;
use crate::types::{DEFAULT_MAX_FRAME_BYTES, HARD_MAX_FRAME_BYTES};

/// JSON-RPC 2.0 request envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    /// Always `"2.0"`.
    pub jsonrpc: String,
    /// Client-assigned correlation identifier.
    pub id: u64,
    /// RPC method name.
    pub method: String,
    /// Optional structured parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonRpcErrorObject {
    /// Numeric error code matching [`HostError::json_rpc_code`].
    pub code: i32,
    /// Human-readable sanitized message.
    pub message: String,
    /// Optional typed [`HostError`] payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<HostError>,
}

/// JSON-RPC 2.0 response envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    /// Always `"2.0"`.
    pub jsonrpc: String,
    /// Correlation identifier copied from the request.
    pub id: u64,
    /// Successful result payload when `error` is `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Error object when the call failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcErrorObject>,
}

/// JSON-RPC 2.0 notification envelope (no `id`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonRpcNotification {
    /// Always `"2.0"`.
    pub jsonrpc: String,
    /// Notification method name.
    pub method: String,
    /// Optional structured parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// Tagged union of every valid NDJSON JSON-RPC 2.0 frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JsonRpcMessage {
    /// Server-to-client or client-to-server request.
    Request(JsonRpcRequest),
    /// Response to an earlier request.
    Response(JsonRpcResponse),
    /// One-way notification.
    Notification(JsonRpcNotification),
}

/// Bounded NDJSON JSON-RPC 2.0 frame reader/writer operating on any async stream.
#[derive(Debug)]
pub struct BoundedNdjsonCodec {
    max_frame_bytes: AtomicU64,
}

impl Default for BoundedNdjsonCodec {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_FRAME_BYTES)
    }
}

impl BoundedNdjsonCodec {
    /// Creates a codec enforcing `max_frame_bytes`, clamped to `[1, HARD_MAX_FRAME_BYTES]`.
    #[must_use]
    pub const fn new(max_frame_bytes: u64) -> Self {
        let clamped = if max_frame_bytes == 0 {
            1
        } else if max_frame_bytes > HARD_MAX_FRAME_BYTES {
            HARD_MAX_FRAME_BYTES
        } else {
            max_frame_bytes
        };
        Self {
            max_frame_bytes: AtomicU64::new(clamped),
        }
    }

    /// Returns the configured maximum frame size in bytes (excluding trailing `\n`).
    #[must_use]
    pub fn max_frame_bytes(&self) -> u64 {
        self.max_frame_bytes.load(Ordering::Acquire)
    }

    /// Updates the negotiated maximum frame size, clamped to `[1, HARD_MAX_FRAME_BYTES]`.
    ///
    /// Returns the effective limit stored in the codec. Both reader and writer tasks share one
    /// codec so the effective limit negotiated by `host.handshake` applies to both directions.
    pub fn set_max_frame_bytes(&self, max_frame_bytes: u64) -> u64 {
        let clamped = max_frame_bytes.clamp(1, HARD_MAX_FRAME_BYTES);
        self.max_frame_bytes.store(clamped, Ordering::Release);
        clamped
    }

    /// Serializes `value` as a single NDJSON line and flushes `writer`.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::FrameTooLarge`] if the encoded line exceeds `max_frame_bytes`,
    /// [`HostError::InvalidRequest`] on JSON serialization failure, or [`HostError::Internal`]
    /// on I/O failure.
    pub async fn write_frame<W, T>(&self, writer: &mut W, value: &T) -> Result<(), HostError>
    where
        W: AsyncWrite + Unpin + Send,
        T: Serialize + Sync,
    {
        let max_frame_bytes = self.max_frame_bytes();
        let mut line = Zeroizing::new(
            serde_json::to_string(value)
                .map_err(|error| HostError::InvalidRequest(error.to_string()))?,
        );
        let line_bytes = u64::try_from(line.len()).unwrap_or(u64::MAX);
        if line_bytes > max_frame_bytes {
            return Err(HostError::FrameTooLarge {
                limit_bytes: max_frame_bytes,
            });
        }
        line.push('\n');
        writer
            .write_all(line.as_bytes())
            .await
            .map_err(|error| HostError::Internal(error.to_string()))?;
        writer
            .flush()
            .await
            .map_err(|error| HostError::Internal(error.to_string()))
    }

    /// Reads one bounded NDJSON line from `reader` and decodes it as `T`.
    ///
    /// Returns `Ok(None)` on clean EOF before any bytes are read. The underlying reader is wrapped
    /// with `take(max_frame_bytes + 1)` before buffering so oversized input never causes unbounded
    /// allocation.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::FrameTooLarge`] when the frame exceeds `max_frame_bytes`,
    /// [`HostError::InvalidRequest`] on invalid UTF-8 / truncated EOF / malformed JSON, or
    /// [`HostError::Internal`] on I/O failure.
    pub async fn read_frame<R, T>(&self, reader: &mut BufReader<R>) -> Result<Option<T>, HostError>
    where
        R: AsyncRead + Unpin + Send,
        T: for<'de> Deserialize<'de>,
    {
        let max_frame_bytes = self.max_frame_bytes();
        let limit = max_frame_bytes.saturating_add(1);
        let mut buf = Zeroizing::new(Vec::new());
        let bytes_read = reader
            .take(limit)
            .read_until(b'\n', &mut buf)
            .await
            .map_err(|error| HostError::Internal(error.to_string()))?;
        if bytes_read == 0 {
            return Ok(None);
        }
        if buf.ends_with(b"\n") {
            buf.pop();
            if buf.ends_with(b"\r") {
                buf.pop();
            }
        } else if u64::try_from(buf.len()).unwrap_or(u64::MAX) > max_frame_bytes {
            return Err(HostError::FrameTooLarge {
                limit_bytes: max_frame_bytes,
            });
        }
        let payload_bytes = u64::try_from(buf.len()).unwrap_or(u64::MAX);
        if payload_bytes > max_frame_bytes {
            return Err(HostError::FrameTooLarge {
                limit_bytes: max_frame_bytes,
            });
        }
        let decoded = serde_json::from_slice(&buf)
            .map_err(|error| HostError::InvalidRequest(error.to_string()))?;
        Ok(Some(decoded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[tokio::test]
    async fn round_trips_embedded_newlines_inside_json_strings() {
        let codec = BoundedNdjsonCodec::default();
        let req = JsonRpcRequest {
            jsonrpc: "2.0".to_owned(),
            id: 7,
            method: "session.send_message".to_owned(),
            params: Some(serde_json::json!({ "text": "line1\nline2\r\nline3" })),
        };
        let mut wire = Vec::new();
        codec.write_frame(&mut wire, &req).await.unwrap();
        assert_eq!(
            wire.iter().filter(|byte| **byte == b'\n').count(),
            1,
            "NDJSON must emit exactly one literal newline terminator"
        );
        let mut reader = BufReader::new(Cursor::new(wire));
        let decoded: Option<JsonRpcRequest> = codec.read_frame(&mut reader).await.unwrap();
        assert_eq!(decoded, Some(req));
        let eof: Option<JsonRpcRequest> = codec.read_frame(&mut reader).await.unwrap();
        assert!(eof.is_none());
    }

    #[tokio::test]
    async fn accepts_frame_at_exact_cap_and_rejects_one_byte_over() {
        let payload = serde_json::json!({ "msg": "abcdef" });
        let exact_bytes = serde_json::to_string(&payload).unwrap().len() as u64;

        let ok_codec = BoundedNdjsonCodec::new(exact_bytes);
        let mut wire = Vec::new();
        ok_codec.write_frame(&mut wire, &payload).await.unwrap();
        let mut reader = BufReader::new(Cursor::new(wire.clone()));
        let decoded: Option<Value> = ok_codec.read_frame(&mut reader).await.unwrap();
        assert_eq!(decoded, Some(payload.clone()));

        let tight_codec = BoundedNdjsonCodec::new(exact_bytes - 1);
        let mut write_buf = Vec::new();
        assert_eq!(
            tight_codec.write_frame(&mut write_buf, &payload).await,
            Err(HostError::FrameTooLarge {
                limit_bytes: exact_bytes - 1
            })
        );
        let mut reader = BufReader::new(Cursor::new(wire));
        assert_eq!(
            tight_codec.read_frame::<_, Value>(&mut reader).await,
            Err(HostError::FrameTooLarge {
                limit_bytes: exact_bytes - 1
            })
        );
    }
}
