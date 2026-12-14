// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Framed JSON application protocol over WebTransport bidirectional streams.
//!
//! Every frame uses a 4-byte big-endian length prefix (`u32`) followed by a
//! UTF-8 JSON [`WireEnvelope`] carrying [`PROTOCOL_VERSION_V1`]. Both ends
//! enforce [`MAX_FRAME_BYTES`] before allocating payload buffers.

use std::fmt;

use ruthere_wire::v1::{WireActivity, WireAvailability, WireSubjectSummary, WireVisibility};
use ruthere_wire::{ClockDomain, PROTOCOL_VERSION_V1, WireEnvelope, WireError};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use wtransport::{RecvStream, SendStream};

use crate::schema::{NetSchema, PrincipalId, ResourceId, RoomId, RoomVisibility};

/// Default maximum encoded frame size (64 KiB) enforced before allocation.
pub(crate) const MAX_FRAME_BYTES: usize = 64 * 1024;

/// Framing, codec, or transport error on a WebTransport stream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ProtocolError {
    /// Underlying WebTransport stream I/O failure.
    Io(String),
    /// Frame length prefix exceeded the configured maximum before allocation.
    FrameTooLarge {
        /// Encoded payload length in bytes.
        len: usize,
        /// Configured upper bound in bytes.
        max: usize,
    },
    /// Stream closed mid-frame (truncated header or payload).
    UnexpectedEof,
    /// JSON serialization or deserialization failed.
    Codec(String),
    /// Received an envelope carrying an unsupported protocol version.
    ProtocolVersionMismatch {
        /// Expected protocol version.
        expected: u16,
        /// Version carried by the received envelope.
        actual: u16,
    },
    /// Canonical wire validation error from `ruthere_wire`.
    Wire(WireError),
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg) => write!(f, "transport I/O error: {msg}"),
            Self::FrameTooLarge { len, max } => {
                write!(f, "frame length {len} exceeds maximum {max} bytes")
            }
            Self::UnexpectedEof => write!(f, "unexpected end of stream while reading frame"),
            Self::Codec(msg) => write!(f, "JSON codec error: {msg}"),
            Self::ProtocolVersionMismatch { expected, actual } => {
                write!(
                    f,
                    "protocol version mismatch: expected v{expected}, got v{actual}"
                )
            }
            Self::Wire(err) => write!(f, "wire validation error: {err}"),
        }
    }
}

impl std::error::Error for ProtocolError {}

impl From<WireError> for ProtocolError {
    fn from(value: WireError) -> Self {
        Self::Wire(value)
    }
}

/// Session authentication handshake sent on the first bidirectional stream of
/// a WebTransport connection.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct AuthRequest {
    /// Application-issued bearer token identifying the session grant.
    pub(crate) token: String,
}

/// Server response to [`AuthRequest`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum AuthResponse {
    /// Session authenticated successfully.
    Accepted {
        /// Server-derived principal identity bound to this connection.
        principal: PrincipalId,
        /// Unique server-assigned session identifier.
        session_id: u64,
        /// Current authoritative server restart epoch.
        server_epoch: u64,
        /// Clock domain advertised for presence timestamps.
        clock_domain: ClockDomain,
    },
    /// Authentication failed; the connection will be closed.
    Rejected {
        /// Human-readable rejection reason.
        reason: String,
    },
}

/// Multiplexing header sent as the first frame of every post-authentication
/// bidirectional stream.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum StreamKind {
    /// Single request-response RPC exchange on this bidirectional stream.
    Rpc(RpcRequest),
    /// Long-lived watch stream exchanging `WireWatchRequest` and
    /// `WireWatchEvent` envelopes.
    Watch,
}

/// Sparse per-facet mutation intent on [`PublishRequest`].
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum FacetPatch<T> {
    /// Leave the previously asserted facet unchanged.
    #[default]
    Keep,
    /// Assert or replace the facet with the given value.
    Set(T),
    /// Explicitly clear the facet.
    Clear,
}

/// Client presence publication request.
///
/// Deliberately omits `subject`, `origin`, `observed_at`, and `expiry`: the
/// server derives identity and provenance from the authenticated session and
/// stamps timestamps and lease deadlines from its authoritative clock.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct PublishRequest {
    /// Target room / context.
    pub(crate) room: RoomId,
    /// Client device or session resource identifier.
    pub(crate) resource: ResourceId,
    /// Requested visibility label for this entry.
    pub(crate) visibility: WireVisibility<RoomVisibility>,
    /// Optional change to the built-in activity facet.
    pub(crate) activity: FacetPatch<WireActivity>,
    /// Optional change to the built-in availability facet.
    pub(crate) availability: FacetPatch<WireAvailability>,
    /// Optional change to the custom `StatusFacet::Focus` extension facet.
    pub(crate) focus: FacetPatch<String>,
}

/// Explicit graceful departure request for one of the caller's own resources.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct RetractRequest {
    /// Target room / context.
    pub(crate) room: RoomId,
    /// Resource identifier to retract.
    pub(crate) resource: ResourceId,
}

/// One-shot RPC requests accepted after session authentication.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum RpcRequest {
    /// Publishes or refreshes presence for the authenticated principal.
    Publish(PublishRequest),
    /// Gracefully retracts one of the authenticated principal's resources.
    Retract(RetractRequest),
    /// Requests a server-authoritative projected roster for `room`.
    ObserveRoster {
        /// Target room / context.
        room: RoomId,
    },
}

/// Machine-readable RPC error categories.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum RpcErrorCode {
    /// Caller lacks authentication for the requested action.
    Unauthorized,
    /// Caller's session grant forbids the target room, visibility, or operation.
    Forbidden,
    /// Request exceeded server wire or store limits.
    LimitExceeded,
}

/// Canonical outcome reported in [`RpcResponse::Published`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum PublishReceiptOutcome {
    /// A new semantic change was recorded at `sequence`.
    Recorded,
    /// A liveness-only heartbeat refreshed metadata and lease expiry without
    /// advancing the retained change sequence.
    Refreshed,
    /// The update carried an observation timestamp older than the stored entry
    /// and was ignored without mutating state or extending any lease.
    IgnoredStale,
}

/// Server response to [`RpcRequest`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum RpcResponse {
    /// Presence publication or heartbeat refresh outcome.
    Published {
        /// Server-assigned observation timestamp.
        observed_at: u64,
        /// Server-assigned lease expiry deadline when applied (`None` when
        /// `outcome == PublishReceiptOutcome::IgnoredStale`).
        expires_at: Option<u64>,
        /// Canonical store publication outcome.
        outcome: PublishReceiptOutcome,
        /// Recorded change sequence when
        /// `outcome == PublishReceiptOutcome::Recorded`.
        sequence: Option<u64>,
    },
    /// Presence retraction succeeded.
    Retracted {
        /// Recorded retraction sequence, or `None` if no matching entry existed.
        sequence: Option<u64>,
    },
    /// Server-authoritative projected roster for the requested room.
    Roster {
        /// Server observation timestamp at roster capture.
        observed_at: u64,
        /// Authoritative per-subject summaries visible to the caller.
        entries: Vec<WireSubjectSummary<NetSchema>>,
    },
    /// Request was rejected by authorization or validation.
    Error {
        /// Error category.
        code: RpcErrorCode,
        /// Human-readable explanation.
        message: String,
    },
}

/// Returns the JSON-encoded byte length of `payload` wrapped in a `v1`
/// [`WireEnvelope`].
pub(crate) fn encoded_envelope_len<T: Serialize>(payload: &T) -> Result<usize, ProtocolError> {
    let envelope = WireEnvelope::v1(payload);
    serde_json::to_vec(&envelope)
        .map(|bytes| bytes.len())
        .map_err(|err| ProtocolError::Codec(err.to_string()))
}

/// Writes one length-prefixed JSON [`WireEnvelope`] frame to `send`.
pub(crate) async fn write_envelope<T: Serialize>(
    send: &mut SendStream,
    payload: &T,
    max_frame_bytes: usize,
) -> Result<(), ProtocolError> {
    let envelope = WireEnvelope::v1(payload);
    write_frame(send, &envelope, max_frame_bytes).await
}

/// Reads one length-prefixed JSON [`WireEnvelope`] frame from `recv`,
/// verifying [`PROTOCOL_VERSION_V1`]. Returns `Ok(None)` on clean EOF before
/// the start of a frame.
pub(crate) async fn read_envelope<T: DeserializeOwned>(
    recv: &mut RecvStream,
    max_frame_bytes: usize,
) -> Result<Option<T>, ProtocolError> {
    let Some(envelope) = read_frame::<WireEnvelope<T>>(recv, max_frame_bytes).await? else {
        return Ok(None);
    };
    if envelope.version != PROTOCOL_VERSION_V1 {
        return Err(ProtocolError::ProtocolVersionMismatch {
            expected: PROTOCOL_VERSION_V1,
            actual: envelope.version,
        });
    }
    Ok(Some(envelope.payload))
}

/// Writes one 4-byte big-endian length-prefixed JSON frame to `send`.
pub(crate) async fn write_frame<T: Serialize>(
    send: &mut SendStream,
    value: &T,
    max_frame_bytes: usize,
) -> Result<(), ProtocolError> {
    let bytes = serde_json::to_vec(value).map_err(|err| ProtocolError::Codec(err.to_string()))?;
    if bytes.len() > max_frame_bytes {
        return Err(ProtocolError::FrameTooLarge {
            len: bytes.len(),
            max: max_frame_bytes,
        });
    }
    let len = u32::try_from(bytes.len()).map_err(|_| ProtocolError::FrameTooLarge {
        len: bytes.len(),
        max: max_frame_bytes,
    })?;
    send.write_all(&len.to_be_bytes())
        .await
        .map_err(|err| ProtocolError::Io(err.to_string()))?;
    send.write_all(&bytes)
        .await
        .map_err(|err| ProtocolError::Io(err.to_string()))?;
    Ok(())
}

/// Reads one 4-byte big-endian length-prefixed JSON frame from `recv`,
/// enforcing `max_frame_bytes` before allocating the payload buffer.
pub(crate) async fn read_frame<T: DeserializeOwned>(
    recv: &mut RecvStream,
    max_frame_bytes: usize,
) -> Result<Option<T>, ProtocolError> {
    let mut header = [0_u8; 4];
    if !read_exact_or_eof(recv, &mut header).await? {
        return Ok(None);
    }
    let len = u32::from_be_bytes(header) as usize;
    if len > max_frame_bytes {
        return Err(ProtocolError::FrameTooLarge {
            len,
            max: max_frame_bytes,
        });
    }
    let mut buf = vec![0_u8; len];
    if !read_exact_or_eof(recv, &mut buf).await? && len > 0 {
        return Err(ProtocolError::UnexpectedEof);
    }
    let value =
        serde_json::from_slice(&buf).map_err(|err| ProtocolError::Codec(err.to_string()))?;
    Ok(Some(value))
}

/// Reads `buf.len()` bytes from `recv`.
///
/// Returns `Ok(false)` only when the stream reaches a clean EOF before a
/// single byte is read; returns `Err(ProtocolError::UnexpectedEof)` if EOF
/// occurs mid-buffer.
async fn read_exact_or_eof(recv: &mut RecvStream, buf: &mut [u8]) -> Result<bool, ProtocolError> {
    if buf.is_empty() {
        return Ok(true);
    }
    let mut filled = 0;
    while filled < buf.len() {
        match recv.read(&mut buf[filled..]).await {
            Ok(Some(0) | None) => {
                if filled == 0 {
                    return Ok(false);
                }
                return Err(ProtocolError::UnexpectedEof);
            }
            Ok(Some(n)) => {
                filled += n;
            }
            Err(wtransport::error::StreamReadError::NotConnected) if filled == 0 => {
                return Ok(false);
            }
            Err(err) => return Err(ProtocolError::Io(err.to_string())),
        }
    }
    Ok(true)
}
