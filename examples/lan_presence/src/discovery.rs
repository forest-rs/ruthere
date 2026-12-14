// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Optional LAN service discovery (`_ruthere._udp.local.`) over mDNS/DNS-SD.
//!
//! Discovery has a single narrow responsibility: locating untrusted candidate
//! endpoints on the local network. Advertisements carry only minimal protocol
//! metadata (`v`, `transport`, `caps`) and **never** include personal presence,
//! private workspace details, credentials, or TLS trust assertions.
//!
//! Authentication and TLS certificate pinning always happen out of band after
//! connecting, and explicit endpoints (`--endpoint`) bypass discovery entirely.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use example_webtransport::client::{
    ClientError, ClientTransportOptions, PresenceClient, Sha256Digest,
};
use mdns_sd::{IfKind, ServiceDaemon, ServiceEvent, ServiceInfo};
use ruthere_wire::PROTOCOL_VERSION_V1;

/// Experimental DNS-SD service type advertised by `lan_presence` servers.
pub(crate) const SERVICE_TYPE: &str = "_ruthere._udp.local.";

/// Advertised transport identifier for WebTransport endpoints.
pub(crate) const TRANSPORT_WEBTRANSPORT: &str = "webtransport";

/// Default capabilities advertised by this example's WebTransport server.
pub(crate) const DEFAULT_CAPABILITIES: &[&str] = &["publish", "roster", "watch"];

const MAX_INSTANCE_NAME_LEN: usize = 63;
const MAX_CAPABILITIES: usize = 8;
const MAX_CAPABILITY_LEN: usize = 24;

/// Error returned while validating, advertising, or browsing LAN services.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum DiscoveryError {
    /// Service advertisement failed validation.
    InvalidAdvertisement(String),
    /// Explicit endpoint URL failed validation.
    InvalidEndpoint(String),
    /// Received malformed or untrusted mDNS record fields.
    MalformedRecord(String),
    /// Underlying mDNS daemon error (for example, multicast unavailable).
    Mdns(String),
}

impl fmt::Display for DiscoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidAdvertisement(msg) => write!(f, "invalid service advertisement: {msg}"),
            Self::InvalidEndpoint(msg) => write!(f, "invalid explicit endpoint: {msg}"),
            Self::MalformedRecord(msg) => write!(f, "malformed discovery record: {msg}"),
            Self::Mdns(msg) => write!(f, "mDNS discovery error: {msg}"),
        }
    }
}

impl std::error::Error for DiscoveryError {}

/// Provenance of a [`CandidateEndpoint`].
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum DiscoverySource {
    /// Located via LAN mDNS/DNS-SD multicast browsing.
    Mdns,
    /// Located via an in-process local registry (deterministic fallback/tests).
    LocalRegistry,
    /// Supplied directly by the caller via `--endpoint` (bypassing discovery).
    Explicit,
}

impl fmt::Display for DiscoverySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mdns => f.write_str("mdns"),
            Self::LocalRegistry => f.write_str("local-registry"),
            Self::Explicit => f.write_str("explicit"),
        }
    }
}

/// Interface scope restricting which host NICs and address families mDNS
/// advertises so DNS-SD records stay consistent with the listening socket.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InterfaceScope {
    /// Advertise across IPv4 interfaces only (for `0.0.0.0` binds).
    Ipv4Only,
    /// Advertise across IPv6 interfaces only (for `::` binds).
    Ipv6Only,
    /// Advertise on the IPv4 loopback interface only (for `127.0.0.1` binds).
    LoopbackV4Only,
    /// Advertise on the IPv6 loopback interface only (for `::1` binds).
    LoopbackV6Only,
    /// Advertise only on the interface owning one specific non-loopback IP.
    SpecificAddress(IpAddr),
}

impl InterfaceScope {
    fn to_mdns_if_kinds(self) -> Vec<IfKind> {
        match self {
            Self::Ipv4Only => vec![IfKind::IPv4],
            Self::Ipv6Only => vec![IfKind::IPv6],
            Self::LoopbackV4Only => vec![IfKind::LoopbackV4],
            Self::LoopbackV6Only => vec![IfKind::LoopbackV6],
            Self::SpecificAddress(addr) => vec![IfKind::Addr(addr)],
        }
    }
}

/// Minimal, non-sensitive service metadata published via DNS-SD.
///
/// Intentionally contains no presence state, workspace names, credentials, or
/// certificate fingerprints.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ServiceAdvertisement {
    /// Human-readable DNS-SD instance label (1..=63 printable ASCII bytes).
    pub(crate) instance_name: String,
    /// Hostname ending in `.local.` (for example, `studio-host.local.`).
    pub(crate) host_name: String,
    /// Optional explicit IP addresses; empty uses family-scoped auto-detection.
    pub(crate) addresses: Vec<IpAddr>,
    /// Interface and address-family scope matching the listening socket.
    pub(crate) interface_scope: InterfaceScope,
    /// Bound UDP/QUIC port for WebTransport.
    pub(crate) port: u16,
    /// Supported `ruthere_wire` protocol version (`PROTOCOL_VERSION_V1`).
    pub(crate) protocol_version: u16,
    /// Advertised transport name (`"webtransport"`).
    pub(crate) transport: String,
    /// Supported capability keywords (`publish`, `watch`, `roster`).
    pub(crate) capabilities: Vec<String>,
}

impl ServiceAdvertisement {
    /// Creates a new `v1` WebTransport advertisement with default capabilities
    /// scoped to IPv4 interfaces.
    #[must_use]
    pub(crate) fn new(instance_name: impl Into<String>, port: u16) -> Self {
        let name = instance_name.into();
        let host_label: String = name
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-')
            .take(32)
            .collect();
        let host_name = if host_label.is_empty() {
            "ruthere.local.".to_owned()
        } else {
            format!("{host_label}.local.")
        };
        Self {
            instance_name: name,
            host_name,
            addresses: Vec::new(),
            interface_scope: InterfaceScope::Ipv4Only,
            port,
            protocol_version: PROTOCOL_VERSION_V1,
            transport: TRANSPORT_WEBTRANSPORT.to_owned(),
            capabilities: DEFAULT_CAPABILITIES
                .iter()
                .map(|cap| (*cap).to_owned())
                .collect(),
        }
    }

    /// Creates an advertisement whose addresses and interface scope strictly
    /// match the server's bound `socket_addr`.
    ///
    /// - `0.0.0.0:port` enables automatic address detection restricted to IPv4
    ///   interfaces only (never advertising unreachable IPv6 addresses).
    /// - `[::]:port` enables automatic address detection restricted to IPv6
    ///   interfaces only.
    /// - Loopback (`127.0.0.1` / `::1`) advertises only that loopback address
    ///   on the matching loopback interface.
    /// - Any specific non-loopback IP advertises only that IP on its owning
    ///   interface (never enabling cross-interface `addr_auto`).
    #[must_use]
    pub(crate) fn for_bind_addr(instance_name: impl Into<String>, socket_addr: SocketAddr) -> Self {
        let mut adv = Self::new(instance_name, socket_addr.port());
        match socket_addr.ip() {
            IpAddr::V4(v4) if v4.is_unspecified() => {
                adv.addresses = Vec::new();
                adv.interface_scope = InterfaceScope::Ipv4Only;
            }
            IpAddr::V6(v6) if v6.is_unspecified() => {
                adv.addresses = Vec::new();
                adv.interface_scope = InterfaceScope::Ipv6Only;
            }
            IpAddr::V4(v4) if v4.is_loopback() => {
                adv.addresses = vec![IpAddr::V4(v4)];
                adv.interface_scope = InterfaceScope::LoopbackV4Only;
            }
            IpAddr::V6(v6) if v6.is_loopback() => {
                adv.addresses = vec![IpAddr::V6(v6)];
                adv.interface_scope = InterfaceScope::LoopbackV6Only;
            }
            specific => {
                adv.addresses = vec![specific];
                adv.interface_scope = InterfaceScope::SpecificAddress(specific);
            }
        }
        adv
    }

    /// Pins explicit IP addresses on the advertisement and aligns
    /// [`Self::interface_scope`] to match.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_addresses(mut self, addresses: Vec<IpAddr>) -> Self {
        if let [only] = addresses.as_slice() {
            self.interface_scope = match only {
                IpAddr::V4(v4) if v4.is_loopback() => InterfaceScope::LoopbackV4Only,
                IpAddr::V6(v6) if v6.is_loopback() => InterfaceScope::LoopbackV6Only,
                IpAddr::V4(v4) if v4.is_unspecified() => InterfaceScope::Ipv4Only,
                IpAddr::V6(v6) if v6.is_unspecified() => InterfaceScope::Ipv6Only,
                specific => InterfaceScope::SpecificAddress(*specific),
            };
        } else if !addresses.is_empty() && addresses.iter().all(IpAddr::is_ipv4) {
            self.interface_scope = InterfaceScope::Ipv4Only;
        } else if !addresses.is_empty() && addresses.iter().all(IpAddr::is_ipv6) {
            self.interface_scope = InterfaceScope::Ipv6Only;
        }
        self.addresses = addresses;
        self
    }

    /// Overrides the advertised protocol version (used in compatibility tests).
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn with_protocol_version(mut self, version: u16) -> Self {
        self.protocol_version = version;
        self
    }

    /// Returns `true` when mDNS should automatically populate host interface
    /// addresses rather than using explicit [`Self::addresses`].
    #[must_use]
    pub(crate) fn uses_addr_auto(&self) -> bool {
        self.addresses.is_empty()
    }

    /// Validates that this advertisement obeys DNS-SD, bind-consistency, and
    /// minimal-metadata rules.
    pub(crate) fn validate(&self) -> Result<(), DiscoveryError> {
        if self.instance_name.is_empty() || self.instance_name.len() > MAX_INSTANCE_NAME_LEN {
            return Err(DiscoveryError::InvalidAdvertisement(format!(
                "instance_name must be 1..={MAX_INSTANCE_NAME_LEN} bytes"
            )));
        }
        if !self
            .instance_name
            .bytes()
            .all(|b| (0x20..=0x7e).contains(&b) && b != b'.')
        {
            return Err(DiscoveryError::InvalidAdvertisement(
                "instance_name must be printable ASCII without dots".to_owned(),
            ));
        }
        if !self.host_name.ends_with(".local.") || self.host_name.len() <= ".local.".len() {
            return Err(DiscoveryError::InvalidAdvertisement(
                "host_name must end with `.local.`".to_owned(),
            ));
        }
        if self.port == 0 {
            return Err(DiscoveryError::InvalidAdvertisement(
                "port must be non-zero".to_owned(),
            ));
        }
        if self.addresses.iter().any(IpAddr::is_unspecified) {
            return Err(DiscoveryError::InvalidAdvertisement(
                "explicit advertised addresses cannot be unspecified (0.0.0.0 / ::)".to_owned(),
            ));
        }
        match self.interface_scope {
            InterfaceScope::Ipv4Only | InterfaceScope::LoopbackV4Only => {
                if self.addresses.iter().any(IpAddr::is_ipv6) {
                    return Err(DiscoveryError::InvalidAdvertisement(
                        "IPv4-only advertisement cannot include IPv6 addresses".to_owned(),
                    ));
                }
            }
            InterfaceScope::Ipv6Only | InterfaceScope::LoopbackV6Only => {
                if self.addresses.iter().any(IpAddr::is_ipv4) {
                    return Err(DiscoveryError::InvalidAdvertisement(
                        "IPv6-only advertisement cannot include IPv4 addresses".to_owned(),
                    ));
                }
            }
            InterfaceScope::SpecificAddress(addr) => {
                if addr.is_unspecified() {
                    return Err(DiscoveryError::InvalidAdvertisement(
                        "specific interface scope cannot be unspecified".to_owned(),
                    ));
                }
                if self.addresses.as_slice() != [addr] {
                    return Err(DiscoveryError::InvalidAdvertisement(
                        "specific interface scope must advertise only its bound address".to_owned(),
                    ));
                }
            }
        }
        if self.transport.is_empty()
            || !self
                .transport
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(DiscoveryError::InvalidAdvertisement(
                "transport must be lowercase ASCII alphanumeric/hyphen".to_owned(),
            ));
        }
        if self.capabilities.len() > MAX_CAPABILITIES {
            return Err(DiscoveryError::InvalidAdvertisement(format!(
                "at most {MAX_CAPABILITIES} capabilities may be advertised"
            )));
        }
        for cap in &self.capabilities {
            if !is_valid_capability(cap) {
                return Err(DiscoveryError::InvalidAdvertisement(format!(
                    "invalid capability token `{cap}`"
                )));
            }
        }
        Ok(())
    }

    /// Returns the DNS-SD full service name (`<instance>._ruthere._udp.local.`).
    #[must_use]
    pub(crate) fn fullname(&self) -> String {
        format!("{}.{SERVICE_TYPE}", self.instance_name)
    }

    /// Encodes the minimal non-sensitive DNS-SD TXT properties.
    #[must_use]
    pub(crate) fn txt_properties(&self) -> Vec<(String, String)> {
        let mut caps: Vec<&str> = self.capabilities.iter().map(String::as_str).collect();
        caps.sort_unstable();
        caps.dedup();
        vec![
            ("v".to_owned(), self.protocol_version.to_string()),
            ("transport".to_owned(), self.transport.clone()),
            ("caps".to_owned(), caps.join(",")),
        ]
    }
}

/// An untrusted candidate Ruthere endpoint returned by discovery or explicit
/// configuration.
///
/// Discovering a `CandidateEndpoint` never establishes trust: callers must
/// verify the server's TLS certificate fingerprint (`--cert-sha256`) and
/// authenticate with an application token (`--token`) after connecting.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CandidateEndpoint {
    /// Human-readable service instance label.
    pub(crate) instance_name: String,
    /// Full DNS-SD service name (or explicit URL label).
    pub(crate) fullname: String,
    /// Advertised hostname or explicit host string.
    pub(crate) host: String,
    /// Candidate IP addresses sorted in dial preference order (non-loopback
    /// IPv4, routable IPv6, loopback IPv4, loopback IPv6, link-local IPv6).
    pub(crate) addresses: Vec<IpAddr>,
    /// Candidate UDP/QUIC port.
    pub(crate) port: u16,
    /// Advertised `ruthere_wire` protocol version.
    pub(crate) protocol_version: u16,
    /// Advertised transport name.
    pub(crate) transport: String,
    /// Advertised capability keywords.
    pub(crate) capabilities: Vec<String>,
    /// Where this candidate came from (`mdns`, `local-registry`, or `explicit`).
    pub(crate) source: DiscoverySource,
}

impl CandidateEndpoint {
    /// Returns `true` when this candidate speaks `PROTOCOL_VERSION_V1` over
    /// WebTransport.
    #[must_use]
    pub(crate) fn is_compatible(&self) -> bool {
        self.protocol_version == PROTOCOL_VERSION_V1 && self.transport == TRANSPORT_WEBTRANSPORT
    }

    /// Returns all candidate `https://<addr>:<port>` URLs in dial preference
    /// order.
    #[must_use]
    pub(crate) fn urls(&self) -> Vec<String> {
        if self.addresses.is_empty() {
            return vec![format!("https://{}:{}", self.host, self.port)];
        }
        self.addresses
            .iter()
            .map(|ip| match ip {
                IpAddr::V4(v4) => format!("https://{v4}:{}", self.port),
                IpAddr::V6(v6) => format!("https://[{v6}]:{}", self.port),
            })
            .collect()
    }

    /// Returns the preferred WebTransport URL for connecting to this candidate.
    #[must_use]
    pub(crate) fn preferred_url(&self) -> String {
        self.urls()
            .into_iter()
            .next()
            .unwrap_or_else(|| format!("https://{}:{}", self.host, self.port))
    }

    /// Builds a [`CandidateEndpoint`] directly from an explicit `https://host:port`
    /// URL without using multicast discovery.
    pub(crate) fn from_explicit_url(url: &str) -> Result<Self, DiscoveryError> {
        let stripped = url.strip_prefix("https://").ok_or_else(|| {
            DiscoveryError::InvalidEndpoint("URL must start with `https://`".to_owned())
        })?;
        let authority = stripped.split('/').next().unwrap_or("");
        if authority.is_empty() {
            return Err(DiscoveryError::InvalidEndpoint(
                "URL is missing host:port".to_owned(),
            ));
        }

        let (host, port_str) = if let Some(rest) = authority.strip_prefix('[') {
            let (ipv6, tail) = rest.split_once("]:").ok_or_else(|| {
                DiscoveryError::InvalidEndpoint(
                    "IPv6 URL must use `https://[addr]:port`".to_owned(),
                )
            })?;
            (ipv6.to_owned(), tail)
        } else {
            let (h, p) = authority.rsplit_once(':').ok_or_else(|| {
                DiscoveryError::InvalidEndpoint("URL must include explicit `:port`".to_owned())
            })?;
            (h.to_owned(), p)
        };

        let port: u16 = port_str.parse().map_err(|_| {
            DiscoveryError::InvalidEndpoint(format!("invalid port `{port_str}` in `{url}`"))
        })?;
        if port == 0 || host.is_empty() {
            return Err(DiscoveryError::InvalidEndpoint(
                "host must be non-empty and port must be non-zero".to_owned(),
            ));
        }

        let addresses = host
            .parse::<IpAddr>()
            .map_or_else(|_| Vec::new(), |ip| vec![ip]);

        Ok(Self {
            instance_name: format!("{host}:{port}"),
            fullname: url.to_owned(),
            host,
            addresses,
            port,
            protocol_version: PROTOCOL_VERSION_V1,
            transport: TRANSPORT_WEBTRANSPORT.to_owned(),
            capabilities: DEFAULT_CAPABILITIES
                .iter()
                .map(|cap| (*cap).to_owned())
                .collect(),
            source: DiscoverySource::Explicit,
        })
    }
}

/// Attempts to connect to `candidate` across every advertised URL in
/// preference order, returning `(connected_url, client)` on the first verified
/// connection.
///
/// Stops immediately if the certificate-pinned server returns
/// [`ClientError::AuthenticationRejected`] (the peer's TLS identity has
/// already been verified, so retrying alternate interfaces with the same
/// rejected token cannot succeed).
pub(crate) async fn connect_candidate(
    candidate: &CandidateEndpoint,
    cert_hash: Sha256Digest,
    token: &str,
    options: ClientTransportOptions,
) -> Result<(String, PresenceClient), ClientError> {
    connect_candidate_urls(&candidate.urls(), cert_hash, token, options).await
}

/// Attempts to connect across an ordered slice of candidate URLs using the
/// caller's configured [`ClientTransportOptions`] (including any
/// `connect_timeout`).
pub(crate) async fn connect_candidate_urls(
    urls: &[String],
    cert_hash: Sha256Digest,
    token: &str,
    options: ClientTransportOptions,
) -> Result<(String, PresenceClient), ClientError> {
    let mut last_err: Option<ClientError> = None;
    for url in urls {
        match PresenceClient::connect_with_options(url, cert_hash.clone(), token, options).await {
            Ok(client) => return Ok((url.clone(), client)),
            Err(err @ ClientError::AuthenticationRejected(_)) => return Err(err),
            Err(err) => {
                last_err = Some(err);
            }
        }
    }
    Err(last_err
        .unwrap_or_else(|| ClientError::Connect("candidate has no dialable URLs".to_owned())))
}

/// Parses and validates a [`CandidateEndpoint`] from raw DNS-SD fields and TXT
/// key-value properties.
pub(crate) fn parse_candidate_from_txt(
    fullname: &str,
    host: &str,
    addresses: Vec<IpAddr>,
    port: u16,
    txt: &BTreeMap<String, String>,
    source: DiscoverySource,
) -> Result<CandidateEndpoint, DiscoveryError> {
    if port == 0 {
        return Err(DiscoveryError::MalformedRecord(
            "service advertised port 0".to_owned(),
        ));
    }
    if addresses.is_empty() {
        return Err(DiscoveryError::MalformedRecord(
            "service resolved with zero IP addresses".to_owned(),
        ));
    }

    let suffix = format!(".{SERVICE_TYPE}");
    let instance_name = fullname
        .strip_suffix(&suffix)
        .unwrap_or(fullname)
        .to_owned();
    if instance_name.is_empty() || instance_name.len() > MAX_INSTANCE_NAME_LEN {
        return Err(DiscoveryError::MalformedRecord(
            "invalid instance name length".to_owned(),
        ));
    }

    let version_str = txt
        .get("v")
        .ok_or_else(|| DiscoveryError::MalformedRecord("missing TXT `v` version key".to_owned()))?;
    let protocol_version: u16 = version_str.parse().map_err(|_| {
        DiscoveryError::MalformedRecord(format!("invalid TXT `v` value `{version_str}`"))
    })?;

    let transport = txt
        .get("transport")
        .filter(|val| !val.is_empty())
        .cloned()
        .ok_or_else(|| DiscoveryError::MalformedRecord("missing TXT `transport` key".to_owned()))?;

    let mut cap_set = BTreeSet::new();
    if let Some(raw_caps) = txt.get("caps") {
        for token in raw_caps.split(',').filter(|s| !s.is_empty()) {
            if cap_set.len() >= MAX_CAPABILITIES {
                break;
            }
            if is_valid_capability(token) {
                cap_set.insert(token.to_owned());
            }
        }
    }

    let mut sorted_addrs = addresses;
    sorted_addrs.sort_by_key(|ip| match ip {
        IpAddr::V4(v4) if !v4.is_loopback() => (0_u8, v4.octets().to_vec()),
        IpAddr::V6(v6) if !v6.is_loopback() && !is_ipv6_link_local(*v6) => {
            (1_u8, v6.octets().to_vec())
        }
        IpAddr::V4(v4) => (2_u8, v4.octets().to_vec()),
        IpAddr::V6(v6) if v6.is_loopback() => (3_u8, v6.octets().to_vec()),
        IpAddr::V6(v6) => (4_u8, v6.octets().to_vec()),
    });
    sorted_addrs.dedup();

    Ok(CandidateEndpoint {
        instance_name,
        fullname: fullname.to_owned(),
        host: host.to_owned(),
        addresses: sorted_addrs,
        port,
        protocol_version,
        transport,
        capabilities: cap_set.into_iter().collect(),
        source,
    })
}

/// Real LAN mDNS/DNS-SD discovery backend powered by `mdns-sd`.
pub(crate) struct MdnsDiscovery {
    daemon: ServiceDaemon,
}

impl fmt::Debug for MdnsDiscovery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MdnsDiscovery").finish_non_exhaustive()
    }
}

/// Active mDNS service registration that unregisters on [`Self::unregister`] or
/// drop.
pub(crate) struct MdnsRegistration {
    daemon: ServiceDaemon,
    fullname: String,
    active: bool,
}

impl fmt::Debug for MdnsRegistration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MdnsRegistration")
            .field("fullname", &self.fullname)
            .field("active", &self.active)
            .finish_non_exhaustive()
    }
}

impl MdnsRegistration {
    /// Explicitly unregisters the service advertisement from the local mDNS
    /// daemon.
    pub(crate) fn unregister(mut self) {
        if self.active {
            let _ = self.daemon.unregister(&self.fullname);
            self.active = false;
        }
    }
}

impl Drop for MdnsRegistration {
    fn drop(&mut self) {
        if self.active {
            let _ = self.daemon.unregister(&self.fullname);
            self.active = false;
        }
    }
}

impl MdnsDiscovery {
    /// Starts an mDNS daemon bound to the standard mDNS port (`5353`).
    pub(crate) fn new() -> Result<Self, DiscoveryError> {
        let daemon = ServiceDaemon::new().map_err(|err| DiscoveryError::Mdns(err.to_string()))?;
        Ok(Self { daemon })
    }

    /// Advertises `adv` under `_ruthere._udp.local.` on the interfaces matching
    /// [`ServiceAdvertisement::interface_scope`].
    pub(crate) fn advertise(
        &self,
        adv: &ServiceAdvertisement,
    ) -> Result<MdnsRegistration, DiscoveryError> {
        adv.validate()?;
        let props = adv.txt_properties();
        let prop_refs: Vec<(&str, &str)> = props
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();

        let ip_list: String = adv
            .addresses
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");

        let mut info = ServiceInfo::new(
            SERVICE_TYPE,
            &adv.instance_name,
            &adv.host_name,
            ip_list.as_str(),
            adv.port,
            prop_refs.as_slice(),
        )
        .map_err(|err| DiscoveryError::Mdns(err.to_string()))?;

        info.set_interfaces(adv.interface_scope.to_mdns_if_kinds());
        if adv.uses_addr_auto() {
            info = info.enable_addr_auto();
        }

        let fullname = info.get_fullname().to_owned();
        self.daemon
            .register(info)
            .map_err(|err| DiscoveryError::Mdns(err.to_string()))?;

        Ok(MdnsRegistration {
            daemon: self.daemon.clone(),
            fullname,
            active: true,
        })
    }

    /// Browses `_ruthere._udp.local.` for `timeout` and returns all valid
    /// resolved candidate endpoints in deterministic sorted order.
    pub(crate) async fn browse(
        &self,
        timeout: Duration,
    ) -> Result<Vec<CandidateEndpoint>, DiscoveryError> {
        let receiver = self
            .daemon
            .browse(SERVICE_TYPE)
            .map_err(|err| DiscoveryError::Mdns(err.to_string()))?;

        let mut discovered: BTreeMap<String, CandidateEndpoint> = BTreeMap::new();
        let deadline = tokio::time::Instant::now() + timeout;

        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, receiver.recv_async()).await {
                Ok(Ok(ServiceEvent::ServiceResolved(info))) => {
                    let mut txt = BTreeMap::new();
                    for prop in info.get_properties().iter() {
                        txt.insert(prop.key().to_owned(), prop.val_str().to_owned());
                    }
                    let addrs: Vec<IpAddr> = info
                        .get_addresses()
                        .iter()
                        .map(mdns_sd::ScopedIp::to_ip_addr)
                        .collect();
                    if let Ok(candidate) = parse_candidate_from_txt(
                        info.get_fullname(),
                        info.get_hostname(),
                        addrs,
                        info.get_port(),
                        &txt,
                        DiscoverySource::Mdns,
                    ) {
                        discovered.insert(candidate.fullname.clone(), candidate);
                    }
                }
                Ok(Ok(ServiceEvent::ServiceRemoved(_ty, fullname))) => {
                    discovered.remove(&fullname);
                }
                Ok(Ok(_)) => {}
                Ok(Err(_)) | Err(_) => break,
            }
        }

        let _ = self.daemon.stop_browse(SERVICE_TYPE);
        Ok(sort_candidates(discovered.into_values().collect()))
    }

    /// Shuts down the background mDNS daemon thread cleanly.
    pub(crate) fn shutdown(self) {
        let _ = self.daemon.shutdown();
    }
}

/// Deterministic in-memory discovery registry mirroring the exact same
/// [`ServiceAdvertisement`] -> [`CandidateEndpoint`] TXT round-trip without
/// requiring multicast UDP sockets.
#[derive(Clone, Debug, Default)]
pub(crate) struct LocalDiscoveryRegistry {
    services: Arc<Mutex<BTreeMap<String, CandidateEndpoint>>>,
}

impl LocalDiscoveryRegistry {
    /// Creates an empty local discovery registry.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Registers an advertisement by encoding and re-parsing its TXT metadata
    /// identically to mDNS resolution.
    pub(crate) fn advertise(&self, adv: &ServiceAdvertisement) -> Result<String, DiscoveryError> {
        adv.validate()?;
        let txt: BTreeMap<String, String> = adv.txt_properties().into_iter().collect();
        let addrs = if adv.addresses.is_empty() {
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]
        } else {
            adv.addresses.clone()
        };
        let fullname = adv.fullname();
        let candidate = parse_candidate_from_txt(
            &fullname,
            &adv.host_name,
            addrs,
            adv.port,
            &txt,
            DiscoverySource::LocalRegistry,
        )?;
        self.services
            .lock()
            .expect("registry mutex poisoned")
            .insert(fullname.clone(), candidate);
        Ok(fullname)
    }

    /// Removes an advertised instance by `fullname`.
    #[cfg(test)]
    pub(crate) fn unregister(&self, fullname: &str) {
        self.services
            .lock()
            .expect("registry mutex poisoned")
            .remove(fullname);
    }

    /// Returns all currently advertised candidates in deterministic sorted order.
    #[must_use]
    pub(crate) fn list(&self) -> Vec<CandidateEndpoint> {
        let guard = self.services.lock().expect("registry mutex poisoned");
        sort_candidates(guard.values().cloned().collect())
    }
}

/// Resolves a named service (`instance_name` or `fullname`) from a list of
/// discovered candidates.
pub(crate) fn select_candidate<'a>(
    candidates: &'a [CandidateEndpoint],
    name: &str,
) -> Result<&'a CandidateEndpoint, DiscoveryError> {
    candidates
        .iter()
        .find(|c| c.instance_name == name || c.fullname == name)
        .ok_or_else(|| {
            DiscoveryError::InvalidEndpoint(format!(
                "no discovered `{SERVICE_TYPE}` service named `{name}`"
            ))
        })
}

/// Formats a [`Sha256Digest`] as lowercase colon-separated hexadecimal bytes.
#[must_use]
pub(crate) fn format_sha256_hex(digest: &Sha256Digest) -> String {
    digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// Parses a 32-byte SHA-256 certificate fingerprint from hex (accepting plain
/// 64-char hex or `:`-separated byte pairs).
pub(crate) fn parse_sha256_hex(input: &str) -> Result<Sha256Digest, DiscoveryError> {
    let hex: String = input
        .chars()
        .filter(|ch| *ch != ':' && !ch.is_whitespace())
        .collect();
    if hex.len() != 64 {
        return Err(DiscoveryError::InvalidEndpoint(format!(
            "SHA-256 fingerprint must be 64 hex characters (32 bytes), got {}",
            hex.len()
        )));
    }
    let mut bytes = [0_u8; 32];
    for (idx, chunk) in hex.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let pair = std::str::from_utf8(chunk).map_err(|_| {
            DiscoveryError::InvalidEndpoint("SHA-256 fingerprint must be ASCII hex".to_owned())
        })?;
        bytes[idx] = u8::from_str_radix(pair, 16).map_err(|_| {
            DiscoveryError::InvalidEndpoint(format!("invalid hex byte `{pair}` in SHA-256"))
        })?;
    }
    Ok(Sha256Digest::new(bytes))
}

const fn is_ipv6_link_local(addr: std::net::Ipv6Addr) -> bool {
    (addr.segments()[0] & 0xffc0) == 0xfe80
}

fn is_valid_capability(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= MAX_CAPABILITY_LEN
        && token
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn sort_candidates(mut items: Vec<CandidateEndpoint>) -> Vec<CandidateEndpoint> {
    items.sort_by(|left, right| {
        left.instance_name
            .cmp(&right.instance_name)
            .then_with(|| left.port.cmp(&right.port))
            .then_with(|| left.fullname.cmp(&right.fullname))
    });
    items
}
