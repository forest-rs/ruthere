// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! WebTransport presence client and [`ruthere_wire::watch::WatchTransport`]
//! implementation driving [`ruthere_wire::watch::AsyncWatcher`].

use std::fmt;
use std::net::{Ipv4Addr, SocketAddr};

use ruthere_wire::ClockDomain;
use ruthere_wire::v1::{WireWatchEvent, WireWatchRequest};
use ruthere_wire::watch::WatchTransport;
use wtransport::tls::Sha256Digest;
use wtransport::{ClientConfig, Connection, Endpoint, RecvStream, SendStream};

use crate::protocol::{
    AuthRequest, AuthResponse, MAX_FRAME_BYTES, ProtocolError, PublishRequest, RetractRequest,
    RpcRequest, RpcResponse, StreamKind, read_envelope, write_envelope,
};
use crate::schema::{NetSchema, PrincipalId, ResourceId, RoomId};

/// Client connection, authentication, or RPC error.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ClientError {
    /// Failed to establish a WebTransport connection.
    Connect(String),
    /// Server rejected the session authentication handshake.
    AuthenticationRejected(String),
    /// Framing, codec, or stream I/O error.
    Protocol(ProtocolError),
    /// Server closed an RPC stream without returning a response.
    EmptyResponse,
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect(msg) => write!(f, "WebTransport connect error: {msg}"),
            Self::AuthenticationRejected(reason) => {
                write!(f, "authentication rejected: {reason}")
            }
            Self::Protocol(err) => write!(f, "{err}"),
            Self::EmptyResponse => write!(f, "server closed RPC stream without a response"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<ProtocolError> for ClientError {
    fn from(value: ProtocolError) -> Self {
        Self::Protocol(value)
    }
}

/// Authenticated WebTransport client connected to a
/// [`crate::server::NetworkedPresenceServer`].
pub(crate) struct PresenceClient {
    connection: Connection,
    principal: PrincipalId,
    session_id: u64,
    server_epoch: u64,
    clock_domain: ClockDomain,
    max_frame_bytes: usize,
}

impl fmt::Debug for PresenceClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PresenceClient")
            .field("principal", &self.principal)
            .field("session_id", &self.session_id)
            .field("server_epoch", &self.server_epoch)
            .field("clock_domain", &self.clock_domain)
            .field("max_frame_bytes", &self.max_frame_bytes)
            .finish_non_exhaustive()
    }
}

impl PresenceClient {
    /// Connects to `url` with SHA-256 certificate pinning and authenticates
    /// with `token`.
    pub(crate) async fn connect(
        url: &str,
        cert_hash: Sha256Digest,
        token: impl Into<String>,
    ) -> Result<Self, ClientError> {
        Self::connect_with_limit(url, cert_hash, token, MAX_FRAME_BYTES).await
    }

    /// Connects with a custom maximum frame size in bytes.
    pub(crate) async fn connect_with_limit(
        url: &str,
        cert_hash: Sha256Digest,
        token: impl Into<String>,
        max_frame_bytes: usize,
    ) -> Result<Self, ClientError> {
        let config = ClientConfig::builder()
            .with_bind_address(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .with_server_certificate_hashes([cert_hash])
            .build();
        let endpoint =
            Endpoint::client(config).map_err(|err| ClientError::Connect(err.to_string()))?;
        let connection = endpoint
            .connect(url)
            .await
            .map_err(|err| ClientError::Connect(err.to_string()))?;

        // Authenticate on the first bidirectional stream.
        let (mut send, mut recv) = connection
            .open_bi()
            .await
            .map_err(|err| ProtocolError::Io(err.to_string()))?
            .await
            .map_err(|err| ProtocolError::Io(err.to_string()))?;

        write_envelope(
            &mut send,
            &AuthRequest {
                token: token.into(),
            },
            max_frame_bytes,
        )
        .await?;
        let _ = send.finish().await;

        let Some(resp) = read_envelope::<AuthResponse>(&mut recv, max_frame_bytes).await? else {
            return Err(ClientError::EmptyResponse);
        };

        match resp {
            AuthResponse::Accepted {
                principal,
                session_id,
                server_epoch,
                clock_domain,
            } => Ok(Self {
                connection,
                principal,
                session_id,
                server_epoch,
                clock_domain,
                max_frame_bytes,
            }),
            AuthResponse::Rejected { reason } => Err(ClientError::AuthenticationRejected(reason)),
        }
    }

    /// Returns the server-authenticated principal bound to this connection.
    #[must_use]
    pub(crate) const fn principal(&self) -> &PrincipalId {
        &self.principal
    }

    /// Returns the server-assigned session identifier.
    #[must_use]
    pub(crate) const fn session_id(&self) -> u64 {
        self.session_id
    }

    /// Returns the server's restart epoch observed during authentication.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn server_epoch(&self) -> u64 {
        self.server_epoch
    }

    /// Sends a session-bound presence publication or heartbeat refresh.
    pub(crate) async fn publish(
        &self,
        request: PublishRequest,
    ) -> Result<RpcResponse, ClientError> {
        self.call_rpc(RpcRequest::Publish(request)).await
    }

    /// Gracefully retracts one of this principal's resources from `room`.
    pub(crate) async fn retract(
        &self,
        room: RoomId,
        resource: ResourceId,
    ) -> Result<RpcResponse, ClientError> {
        self.call_rpc(RpcRequest::Retract(RetractRequest { room, resource }))
            .await
    }

    /// Fetches the server-authoritative projected roster for `room`.
    pub(crate) async fn observe_roster(&self, room: RoomId) -> Result<RpcResponse, ClientError> {
        self.call_rpc(RpcRequest::ObserveRoster { room }).await
    }

    /// Opens a persistent bidirectional WebTransport stream implementing
    /// [`WatchTransport`] for [`ruthere_wire::watch::AsyncWatcher`].
    pub(crate) async fn open_watch_transport(
        &self,
    ) -> Result<WebTransportWatchTransport, ClientError> {
        let (mut send, recv) = self
            .connection
            .open_bi()
            .await
            .map_err(|err| ProtocolError::Io(err.to_string()))?
            .await
            .map_err(|err| ProtocolError::Io(err.to_string()))?;

        write_envelope(&mut send, &StreamKind::Watch, self.max_frame_bytes).await?;
        Ok(WebTransportWatchTransport {
            send,
            recv: Some(recv),
            max_frame_bytes: self.max_frame_bytes,
        })
    }

    /// Sends a raw oversized frame header on a new bidirectional stream to
    /// verify server-side bounded-frame rejection.
    #[cfg(test)]
    pub(crate) async fn send_oversized_frame(
        &self,
        advertised_len: u32,
    ) -> Result<bool, ClientError> {
        let (mut send, mut recv) = self
            .connection
            .open_bi()
            .await
            .map_err(|err| ProtocolError::Io(err.to_string()))?
            .await
            .map_err(|err| ProtocolError::Io(err.to_string()))?;

        send.write_all(&advertised_len.to_be_bytes())
            .await
            .map_err(|err| ProtocolError::Io(err.to_string()))?;
        let _ = send.finish().await;

        let mut buf = [0_u8; 16];
        match recv.read(&mut buf).await {
            Ok(None | Some(0)) | Err(_) => Ok(true),
            Ok(Some(_)) => Ok(false),
        }
    }

    /// Gracefully closes the underlying WebTransport connection.
    pub(crate) fn close(&self) {
        self.connection.close(0_u32.into(), b"client disconnect");
    }

    async fn call_rpc(&self, rpc: RpcRequest) -> Result<RpcResponse, ClientError> {
        let (mut send, mut recv) = self
            .connection
            .open_bi()
            .await
            .map_err(|err| ProtocolError::Io(err.to_string()))?
            .await
            .map_err(|err| ProtocolError::Io(err.to_string()))?;

        write_envelope(&mut send, &StreamKind::Rpc(rpc), self.max_frame_bytes).await?;
        let _ = send.finish().await;

        let Some(resp) = read_envelope::<RpcResponse>(&mut recv, self.max_frame_bytes).await?
        else {
            return Err(ClientError::EmptyResponse);
        };
        Ok(resp)
    }
}

/// Persistent WebTransport bidirectional stream implementing
/// [`ruthere_wire::watch::WatchTransport`] for [`NetSchema`].
pub(crate) struct WebTransportWatchTransport {
    send: SendStream,
    recv: Option<RecvStream>,
    max_frame_bytes: usize,
}

impl fmt::Debug for WebTransportWatchTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebTransportWatchTransport")
            .field("max_frame_bytes", &self.max_frame_bytes)
            .finish_non_exhaustive()
    }
}

impl WebTransportWatchTransport {
    /// Sends a QUIC `STOP_SENDING` signal on the receive half while keeping
    /// the client send half open, forcing server-side writer failure while the
    /// server reader stays suspended.
    #[cfg(test)]
    pub(crate) fn stop_receiving(&mut self) {
        if let Some(recv) = self.recv.take() {
            recv.stop(0_u32.into());
        }
    }
}

impl WatchTransport<NetSchema> for WebTransportWatchTransport {
    type Error = ProtocolError;

    async fn send_request(
        &mut self,
        request: WireWatchRequest<NetSchema>,
    ) -> Result<(), Self::Error> {
        write_envelope(&mut self.send, &request, self.max_frame_bytes).await
    }

    async fn next_event(&mut self) -> Result<Option<WireWatchEvent<NetSchema>>, Self::Error> {
        let Some(recv) = self.recv.as_mut() else {
            return Ok(None);
        };
        read_envelope(recv, self.max_frame_bytes).await
    }
}
