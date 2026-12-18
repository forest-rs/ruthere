// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! WebTransport presence client and [`ruthere_wire::watch::WatchTransport`]
//! implementation driving [`ruthere_wire::watch::AsyncWatcher`].

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::time::Duration;

use ruthere_wire::ClockDomain;
use ruthere_wire::v1::{WireWatchEvent, WireWatchRequest};
use ruthere_wire::watch::WatchTransport;
use wtransport::config::{DnsLookupFuture, DnsResolver};
pub use wtransport::tls::Sha256Digest;
use wtransport::{ClientConfig, Connection, Endpoint, RecvStream, SendStream};

use crate::protocol::{
    AuthRequest, AuthResponse, MAX_FRAME_BYTES, ProtocolError, PublishRequest, RetractRequest,
    RpcRequest, RpcResponse, StreamKind, read_envelope, write_envelope,
};
use crate::schema::{NetSchema, PrincipalId, ResourceId, RoomId};
use crate::server::{DEFAULT_KEEP_ALIVE_INTERVAL, DEFAULT_MAX_IDLE_TIMEOUT};

/// Client connection, authentication, or RPC error.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClientError {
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

/// Default per-address connection handshake timeout when dialing endpoints.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// Client transport options controlling framing and QUIC liveness independently
/// of presence heartbeats.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClientTransportOptions {
    /// Maximum encoded frame size in bytes enforced before allocation.
    pub max_frame_bytes: usize,
    /// Optional QUIC keep-alive interval keeping idle watch streams alive
    /// without extending any Ruthere presence lease.
    pub keep_alive_interval: Option<Duration>,
    /// Optional QUIC maximum idle timeout.
    pub max_idle_timeout: Option<Duration>,
    /// Optional per-address QUIC connect timeout used when dialing resolved
    /// IP candidates so unreachable address families fall back promptly.
    pub connect_timeout: Option<Duration>,
}

impl Default for ClientTransportOptions {
    fn default() -> Self {
        Self {
            max_frame_bytes: MAX_FRAME_BYTES,
            keep_alive_interval: Some(DEFAULT_KEEP_ALIVE_INTERVAL),
            max_idle_timeout: Some(DEFAULT_MAX_IDLE_TIMEOUT),
            connect_timeout: Some(DEFAULT_CONNECT_TIMEOUT),
        }
    }
}

/// Authenticated WebTransport client connected to a
/// [`NetworkedPresenceServer`](crate::server::NetworkedPresenceServer).
pub struct PresenceClient {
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
    pub async fn connect(
        url: &str,
        cert_hash: Sha256Digest,
        token: impl Into<String>,
    ) -> Result<Self, ClientError> {
        Self::connect_with_options(url, cert_hash, token, ClientTransportOptions::default()).await
    }

    /// Connects with a custom maximum frame size in bytes.
    pub async fn connect_with_limit(
        url: &str,
        cert_hash: Sha256Digest,
        token: impl Into<String>,
        max_frame_bytes: usize,
    ) -> Result<Self, ClientError> {
        Self::connect_with_options(
            url,
            cert_hash,
            token,
            ClientTransportOptions {
                max_frame_bytes,
                ..ClientTransportOptions::default()
            },
        )
        .await
    }

    /// Connects with explicit framing and QUIC transport keepalive / idle
    /// timeout options.
    ///
    /// Resolves hostname URLs (such as `https://localhost:PORT`) before
    /// selecting the client UDP socket family, matching IPv4 sockets to IPv4
    /// targets and IPv6 sockets to IPv6 targets, and falling back across all
    /// resolved addresses in preference order.
    pub async fn connect_with_options(
        url: &str,
        cert_hash: Sha256Digest,
        token: impl Into<String>,
        options: ClientTransportOptions,
    ) -> Result<Self, ClientError> {
        let token = token.into();
        let resolved_addrs = resolve_url_addresses(url).await?;
        let mut last_err: Option<ClientError> = None;

        for remote_addr in resolved_addrs {
            match connect_resolved_addr(url, remote_addr, cert_hash.clone(), &token, options).await
            {
                Ok(client) => return Ok(client),
                Err(err @ ClientError::AuthenticationRejected(_)) => return Err(err),
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            ClientError::Connect(format!("no reachable address found for `{url}`"))
        }))
    }

    /// Returns the server-authenticated principal bound to this connection.
    #[must_use]
    pub const fn principal(&self) -> &PrincipalId {
        &self.principal
    }

    /// Returns the server-assigned session identifier.
    #[must_use]
    pub const fn session_id(&self) -> u64 {
        self.session_id
    }

    /// Returns the server's restart epoch observed during authentication.
    #[must_use]
    pub const fn server_epoch(&self) -> u64 {
        self.server_epoch
    }

    /// Sends a session-bound presence publication or heartbeat refresh.
    pub async fn publish(&self, request: PublishRequest) -> Result<RpcResponse, ClientError> {
        self.call_rpc(RpcRequest::Publish(request)).await
    }

    /// Gracefully retracts one of this principal's resources from `room`.
    pub async fn retract(
        &self,
        room: RoomId,
        resource: ResourceId,
    ) -> Result<RpcResponse, ClientError> {
        self.call_rpc(RpcRequest::Retract(RetractRequest { room, resource }))
            .await
    }

    /// Fetches the server-authoritative projected roster for `room`.
    pub async fn observe_roster(&self, room: RoomId) -> Result<RpcResponse, ClientError> {
        self.call_rpc(RpcRequest::ObserveRoster { room }).await
    }

    /// Opens a persistent bidirectional WebTransport stream implementing
    /// [`WatchTransport`] for [`ruthere_wire::watch::AsyncWatcher`].
    pub async fn open_watch_transport(&self) -> Result<WebTransportWatchTransport, ClientError> {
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
    pub async fn send_oversized_frame(&self, advertised_len: u32) -> Result<bool, ClientError> {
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
    pub fn close(&self) {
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
pub struct WebTransportWatchTransport {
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
    pub fn stop_receiving(&mut self) {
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

#[derive(Clone, Copy, Debug)]
struct PinnedAddrResolver(SocketAddr);

impl DnsResolver for PinnedAddrResolver {
    fn resolve(&self, _host: &str) -> Pin<Box<dyn DnsLookupFuture>> {
        let addr = self.0;
        Box::pin(async move { Ok(Some(addr)) })
    }
}

async fn connect_resolved_addr(
    url: &str,
    remote_addr: SocketAddr,
    cert_hash: Sha256Digest,
    token: &str,
    options: ClientTransportOptions,
) -> Result<PresenceClient, ClientError> {
    let bind_addr = match remote_addr.ip() {
        IpAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        IpAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    };
    let config = ClientConfig::builder()
        .with_bind_address(bind_addr)
        .with_server_certificate_hashes([cert_hash])
        .keep_alive_interval(options.keep_alive_interval)
        .max_idle_timeout(options.max_idle_timeout)
        .map_err(|err| ClientError::Connect(format!("invalid max_idle_timeout: {err:?}")))?
        .dns_resolver(PinnedAddrResolver(remote_addr))
        .build();
    let endpoint = Endpoint::client(config).map_err(|err| ClientError::Connect(err.to_string()))?;

    let connection = if let Some(timeout) = options.connect_timeout {
        tokio::time::timeout(timeout, endpoint.connect(url))
            .await
            .map_err(|_| {
                ClientError::Connect(format!(
                    "connection to `{url}` ({remote_addr}) timed out after {} ms",
                    timeout.as_millis()
                ))
            })?
            .map_err(|err| ClientError::Connect(err.to_string()))?
    } else {
        endpoint
            .connect(url)
            .await
            .map_err(|err| ClientError::Connect(err.to_string()))?
    };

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
            token: token.to_owned(),
        },
        options.max_frame_bytes,
    )
    .await?;
    let _ = send.finish().await;

    let Some(resp) = read_envelope::<AuthResponse>(&mut recv, options.max_frame_bytes).await?
    else {
        return Err(ClientError::EmptyResponse);
    };

    match resp {
        AuthResponse::Accepted {
            principal,
            session_id,
            server_epoch,
            clock_domain,
        } => Ok(PresenceClient {
            connection,
            principal,
            session_id,
            server_epoch,
            clock_domain,
            max_frame_bytes: options.max_frame_bytes,
        }),
        AuthResponse::Rejected { reason } => Err(ClientError::AuthenticationRejected(reason)),
    }
}

async fn resolve_url_addresses(url: &str) -> Result<Vec<SocketAddr>, ClientError> {
    let (host, port) = parse_url_host_port(url)?;
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }

    let resolved = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|err| {
            ClientError::Connect(format!("DNS lookup for `{host}:{port}` failed: {err}"))
        })?;
    let mut addrs: Vec<SocketAddr> = resolved.collect();
    if addrs.is_empty() {
        return Err(ClientError::Connect(format!(
            "DNS lookup for `{host}:{port}` returned no addresses"
        )));
    }
    addrs.sort_by_key(|addr| match addr.ip() {
        IpAddr::V4(v4) if !v4.is_loopback() => (0_u8, v4.octets().to_vec(), addr.port()),
        IpAddr::V6(v6) if !v6.is_loopback() && (v6.segments()[0] & 0xffc0) != 0xfe80 => {
            (1_u8, v6.octets().to_vec(), addr.port())
        }
        IpAddr::V4(v4) => (2_u8, v4.octets().to_vec(), addr.port()),
        IpAddr::V6(v6) if v6.is_loopback() => (3_u8, v6.octets().to_vec(), addr.port()),
        IpAddr::V6(v6) => (4_u8, v6.octets().to_vec(), addr.port()),
    });
    addrs.dedup();
    Ok(addrs)
}

fn parse_url_host_port(url: &str) -> Result<(String, u16), ClientError> {
    let stripped = url
        .strip_prefix("https://")
        .ok_or_else(|| ClientError::Connect(format!("URL `{url}` must start with `https://`")))?;
    let authority = stripped.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err(ClientError::Connect(format!(
            "URL `{url}` is missing authority"
        )));
    }

    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (ipv6, tail) = rest.split_once(']').ok_or_else(|| {
            ClientError::Connect(format!("malformed IPv6 literal in URL `{url}`"))
        })?;
        let port = if let Some(port_str) = tail.strip_prefix(':') {
            port_str.parse::<u16>().map_err(|_| {
                ClientError::Connect(format!("invalid port `{port_str}` in URL `{url}`"))
            })?
        } else if tail.is_empty() {
            443
        } else {
            return Err(ClientError::Connect(format!(
                "invalid authority `{authority}` in URL `{url}`"
            )));
        };
        (ipv6.to_owned(), port)
    } else if let Some((h, port_str)) = authority.rsplit_once(':') {
        let port = port_str.parse::<u16>().map_err(|_| {
            ClientError::Connect(format!("invalid port `{port_str}` in URL `{url}`"))
        })?;
        (h.to_owned(), port)
    } else {
        (authority.to_owned(), 443)
    };

    if host.is_empty() || port == 0 {
        return Err(ClientError::Connect(format!(
            "URL `{url}` must contain a non-empty host and non-zero port"
        )));
    }
    Ok((host, port))
}
