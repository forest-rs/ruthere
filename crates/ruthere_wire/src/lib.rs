// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

#![no_std]

//! Portable, versioned wire representations, serialization, and remote
//! watch/resync replication for `ruthere` (`#![no_std]` + `alloc`).
//!
//! `ruthere_wire` sits at the process boundary outside `ruthere_core` and
//! `ruthere`. It keeps the in-process presence crates free of serialization
//! and protocol-compatibility concerns while giving networked applications:
//!
//! - [`v1`]: explicit, versioned, format-agnostic (`serde`) data transfer
//!   objects and untrusted-input validation rules ([`WireLimits`]).
//! - [`watch`]: runtime-agnostic server/client replication state machines
//!   ([`watch::WatchHost`], [`watch::BoundedWatchQueue`],
//!   [`watch::RemoteReplica`], [`watch::WatchTransport`],
//!   [`watch::AsyncWatcher`]) using only `core::future::Future`.
//!
//! # Typical Server-to-Client Flow (Where Each Type Goes)
//!
//! 1. **Server side:** create a [`watch::WatchHost`] with a fresh restart
//!    `epoch`, [`ClockDomain`], and [`WireLimits`]. Derive an opaque
//!    `observer_view` (for example `(principal_id, policy_revision)`) and
//!    `VisibilityPolicy` from each authenticated session.
//!    - Pass incoming [`v1::WireWatchRequest`]s to
//!      [`watch::WatchHost::handle_request`] to produce a [`v1::WireWatchEvent`].
//!    - Fan out incremental changes via [`watch::WatchHost::poll`] and buffer
//!      outbound events per subscriber in [`watch::BoundedWatchQueue`].
//!    - Wrap serialized frames in [`WireEnvelope::v1`] (enforcing transport
//!      byte-size frame limits before deserializing).
//! 2. **Client side:** maintain a local mirror with [`watch::RemoteReplica`]
//!    (`begin_request` -> send [`v1::WireWatchRequest`] -> receive
//!    [`v1::WireWatchEvent`] -> `apply_event`), or automate the protocol
//!    lifecycle (`Subscribe -> Baseline -> Delta -> Resume -> ResyncRequired ->
//!    Baseline`) with [`watch::AsyncWatcher`] over any [`watch::WatchTransport`]
//!    (when a stream disconnects, callers reconnect and supply the replacement
//!    transport via [`watch::AsyncWatcher::replace_transport`], and the driver
//!    handles `Resume` and resynchronization automatically).
//! 3. **One-shot RPCs / rosters:** convert canonical values via
//!    [`v1::WireUpdate::from_canonical`], [`v1::WireSnapshot::from_canonical`],
//!    or [`v1::WireSubjectSummary::from_canonical`], and validate untrusted
//!    wire payloads with `try_into_canonical(&limits)`.
//!
//! # Architectural Contracts
//!
//! - **Explicit versioning:** Top-level payloads are wrapped in
//!   [`WireEnvelope`] carrying [`PROTOCOL_VERSION_V1`], and portable types live
//!   under [`v1`] so Rust's internal store types never become an accidental
//!   permanent protocol.
//! - **Format independence:** Wire types implement [`serde::Serialize`] and
//!   [`serde::Deserialize`] without depending on any concrete codec (JSON,
//!   postcard, CBOR, or custom binary framing all work). Conversions
//!   (`from_canonical` / `try_into_canonical`) also work without Serde for
//!   applications with custom binary codecs.
//! - **Marker-independent bounds:** Types parameterized by a
//!   [`ruthere_core::PresenceSchema`] only constrain the associated axis types,
//!   never the schema marker itself.
//! - **Extension bridging:** [`WireExtension`] is implemented out of the box
//!   for [`ruthere_core::Never`] so schemas without custom extension facets
//!   serialize and deserialize immediately without modifying `ruthere_core`.
//!   Custom extension facets can use [`impl_wire_extension!`] for passthrough
//!   Serde or implement [`WireExtension`] manually for decoupled wire DTOs and
//!   untrusted-payload validation.
//! - **Bounded validation:** Converting untrusted wire structures into
//!   canonical `ruthere_core` / `ruthere` values checks [`WireLimits`]
//!   and structural invariants (such as unique facet kinds per snapshot, unique
//!   entries per baseline, and strictly increasing delta sequences). Callers
//!   should still enforce byte-size frame limits at the transport layer before
//!   deserialization.
//! - **Server-authoritative expiry:** [`v1::WireBaseline`] and
//!   [`v1::WireSnapshot`] carry `expiry` as informational server-clock metadata
//!   only. Because `ruthere::InMemoryStore` coalesces liveness-only heartbeats
//!   without advancing the retained sequence, remote consumers must rely on
//!   server [`v1::WireChangeKind::Expired`] events or baseline replacement
//!   rather than running local TTL eviction timers.
//!
//! # Example: `WatchHost` + `RemoteReplica` Round-Trip
//!
//! Use owned axis types (such as `String` or integer IDs) so [`WireEnvelope`]
//! payloads implement `serde::de::DeserializeOwned` and can be serialized and
//! deserialized across network buffers with any Serde codec (JSON, postcard,
//! CBOR, etc.).
//!
//! ```
//! use ruthere::{
//!     Activity, Availability, Expiry, PresenceAddress, PresenceUpdate, Schema, Timestamp,
//!     Visibility, WatchScope, by_visibility_label,
//! };
//! use ruthere_wire::watch::{ApplyOutcome, RemoteReplica, WatchHost};
//! use ruthere_wire::{ClockDomain, WireEnvelope, WireLimits};
//!
//! type RoomSchema = Schema<String, String, String, String, ()>;
//!
//! // Server side: authoritative WatchHost with a fresh restart epoch.
//! let limits = WireLimits::default();
//! let mut host = WatchHost::<RoomSchema>::new(1, ClockDomain::MonotonicMillis).with_limits(limits);
//! let scope = WatchScope::Context(String::from("room-1"));
//! let observer_view = ("bob", 1_u64);
//! let public_only = by_visibility_label(|vis: &Visibility<()>| matches!(vis, Visibility::Public));
//!
//! // Client side: RemoteReplica drives Subscribe -> Baseline -> Delta.
//! let mut replica = RemoteReplica::<RoomSchema>::new();
//! let req = WireEnvelope::v1(replica.begin_request(&scope));
//! let baseline_event = host
//!     .handle_request(&req.into_v1().unwrap(), &observer_view, &public_only)
//!     .unwrap();
//! assert!(matches!(
//!     replica.apply_event(baseline_event, &limits).unwrap(),
//!     ApplyOutcome::BaselineApplied { snapshot_count: 0, .. }
//! ));
//!
//! // Server receives an update (validated against WireLimits) and polls a delta.
//! host.try_receive(
//!     PresenceUpdate::new(
//!         PresenceAddress::new(
//!             String::from("alice"),
//!             String::from("room-1"),
//!             Some(String::from("laptop")),
//!         ),
//!         String::from("session/alice"),
//!         Visibility::Public,
//!         Timestamp::new(100),
//!         Expiry::At(Timestamp::new(60_100)),
//!     )
//!     .set_availability(Availability::Available)
//!     .set_activity(Activity::Editing),
//! )
//! .unwrap();
//! let pos = replica.position().unwrap();
//! let delta = host
//!     .poll(replica.generation(), &scope, &observer_view, &public_only, pos)
//!     .unwrap();
//! assert!(matches!(
//!     replica.apply_event(delta, &limits).unwrap(),
//!     ApplyOutcome::DeltaApplied { applied_changes: 1, .. }
//! ));
//! assert_eq!(replica.len(), 1);
//! ```

extern crate alloc;

use alloc::string::String;
use core::fmt;

use ruthere_core::{ExtensionFacet, Never};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub mod v1;
pub mod watch;

#[cfg(test)]
mod tests;

/// Current wire protocol version supported by [`v1`].
pub const PROTOCOL_VERSION_V1: u16 = 1;

/// Clock domain describing the units and origin of [`v1::WireTimestamp`] values
/// exchanged across a process boundary.
///
/// `ruthere_core::Timestamp` is intentionally unit-agnostic in-process. When
/// crossing a network boundary, peers exchange `ClockDomain` explicitly (for
/// example on [`v1::WireBaseline`]) so timestamp interpretation is never
/// guessed.
#[derive(
    Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize,
)]
pub enum ClockDomain {
    /// Milliseconds since the Unix epoch (`1970-01-01T00:00:00Z`), assigned by
    /// the authoritative server.
    #[default]
    UnixMillis,
    /// Monotonic milliseconds relative to the server's current stream epoch.
    MonotonicMillis,
    /// Application-defined logical clock or custom unit.
    Logical,
}

/// Semantic element limits enforced when validating untrusted wire payloads.
///
/// `WireLimits` guards against structurally oversized decoded payloads (for
/// example, a snapshot claiming thousands of facets or a delta batch claiming
/// millions of changes). Transport layers should additionally bound raw frame
/// byte lengths *before* invoking a deserializer.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct WireLimits {
    /// Maximum number of materialized facets permitted in a single
    /// [`v1::WireSnapshot`].
    pub max_facets_per_snapshot: usize,
    /// Maximum number of facet changes permitted in a single
    /// [`v1::WireUpdate`].
    pub max_changes_per_update: usize,
    /// Maximum number of snapshots permitted in a single [`v1::WireBaseline`].
    pub max_snapshots_per_baseline: usize,
    /// Maximum number of retained changes permitted in a single
    /// [`v1::WireDeltaBatch`].
    pub max_changes_per_batch: usize,
    /// Maximum number of contributing resource snapshots permitted in a single
    /// [`v1::WireSubjectSummary`].
    pub max_snapshots_per_summary: usize,
}

impl Default for WireLimits {
    fn default() -> Self {
        Self {
            max_facets_per_snapshot: 64,
            max_changes_per_update: 64,
            max_snapshots_per_baseline: 10_000,
            max_changes_per_batch: 1_024,
            max_snapshots_per_summary: 256,
        }
    }
}

impl WireLimits {
    /// Returns limits with no semantic collection caps (`usize::MAX`).
    ///
    /// Intended for trusted in-process tests or callers enforcing limits
    /// elsewhere.
    #[must_use]
    pub const fn unbounded() -> Self {
        Self {
            max_facets_per_snapshot: usize::MAX,
            max_changes_per_update: usize::MAX,
            max_snapshots_per_baseline: usize::MAX,
            max_changes_per_batch: usize::MAX,
            max_snapshots_per_summary: usize::MAX,
        }
    }

    pub(crate) const fn check(
        &self,
        kind: WireLimitKind,
        actual: usize,
        max: usize,
    ) -> Result<(), WireError> {
        if actual > max {
            Err(WireError::LimitExceeded { kind, actual, max })
        } else {
            Ok(())
        }
    }
}

/// Identifies which [`WireLimits`] cap was exceeded by an untrusted payload.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum WireLimitKind {
    /// Exceeded [`WireLimits::max_facets_per_snapshot`].
    FacetsPerSnapshot,
    /// Exceeded [`WireLimits::max_changes_per_update`].
    ChangesPerUpdate,
    /// Exceeded [`WireLimits::max_snapshots_per_baseline`].
    SnapshotsPerBaseline,
    /// Exceeded [`WireLimits::max_changes_per_batch`].
    ChangesPerBatch,
    /// Exceeded [`WireLimits::max_snapshots_per_summary`].
    SnapshotsPerSummary,
}

impl fmt::Display for WireLimitKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FacetsPerSnapshot => f.write_str("facets per snapshot"),
            Self::ChangesPerUpdate => f.write_str("changes per update"),
            Self::SnapshotsPerBaseline => f.write_str("snapshots per baseline"),
            Self::ChangesPerBatch => f.write_str("changes per batch"),
            Self::SnapshotsPerSummary => f.write_str("snapshots per summary"),
        }
    }
}

/// Validation or protocol-compatibility error produced when decoding or
/// converting untrusted wire payloads.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WireError {
    /// A [`WireEnvelope`] carried a protocol version not supported by this
    /// decoder.
    UnsupportedVersion {
        /// Version found in the envelope.
        found: u16,
        /// Version expected by the decoder.
        supported: u16,
    },
    /// A collection in the wire payload exceeded the configured [`WireLimits`].
    LimitExceeded {
        /// Which limit was violated.
        kind: WireLimitKind,
        /// Actual element count found in the payload.
        actual: usize,
        /// Configured maximum permitted.
        max: usize,
    },
    /// A materialized snapshot asserted more than one facet of the same kind.
    DuplicateSnapshotFacet,
    /// A baseline contained more than one snapshot with the same
    /// `(address, origin)` key.
    DuplicateBaselineEntry,
    /// A delta batch had mismatched epochs, mismatched view tokens, or
    /// `to.sequence < from.sequence`.
    InvalidBatchRange {
        /// Starting position of the batch.
        from: v1::WatchPosition,
        /// Ending position of the batch.
        to: v1::WatchPosition,
    },
    /// A delta batch contained changes that were not strictly increasing or
    /// fell outside `(from.sequence, to.sequence]`.
    InvalidChangeOrder {
        /// Lower exclusive bound (batch `from.sequence` or prior change).
        previous: u64,
        /// Offending change sequence.
        sequence: u64,
        /// Upper inclusive bound (`batch.to.sequence`).
        max_sequence: u64,
    },
    /// A projected subject summary violated structural invariants.
    InvalidSummary(&'static str),
    /// An application-defined [`WireExtension`] rejected an untrusted payload.
    InvalidExtension(String),
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedVersion { found, supported } => {
                write!(
                    f,
                    "unsupported wire protocol version {found} (supported: {supported})"
                )
            }
            Self::LimitExceeded { kind, actual, max } => {
                write!(f, "wire limit exceeded for {kind}: {actual} > {max}")
            }
            Self::DuplicateSnapshotFacet => {
                f.write_str("wire snapshot contains duplicate facet kind")
            }
            Self::DuplicateBaselineEntry => {
                f.write_str("wire baseline contains duplicate (address, origin) entry")
            }
            Self::InvalidBatchRange { from, to } => write!(
                f,
                "invalid delta batch range: (epoch={}, view={}, seq={}) -> (epoch={}, view={}, seq={})",
                from.epoch, from.view.0, from.sequence, to.epoch, to.view.0, to.sequence
            ),
            Self::InvalidChangeOrder {
                previous,
                sequence,
                max_sequence,
            } => write!(
                f,
                "delta change sequence {sequence} must satisfy {previous} < sequence <= {max_sequence}"
            ),
            Self::InvalidSummary(reason) => write!(f, "invalid wire subject summary: {reason}"),
            Self::InvalidExtension(reason) => write!(f, "invalid wire extension facet: {reason}"),
        }
    }
}

impl core::error::Error for WireError {}

/// Explicitly versioned top-level wire envelope.
///
/// Wraps any wire payload (`v1::WireWatchEvent`, `v1::WireWatchRequest`,
/// `v1::WireUpdate`, or an application-defined roster DTO) alongside a protocol
/// version tag so incompatible peers fail fast with
/// [`WireError::UnsupportedVersion`].
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct WireEnvelope<T> {
    /// Wire protocol version (for example [`PROTOCOL_VERSION_V1`]).
    pub version: u16,
    /// Versioned payload body.
    pub payload: T,
}

impl<T> WireEnvelope<T> {
    /// Wraps `payload` in a [`PROTOCOL_VERSION_V1`] envelope.
    #[must_use]
    pub const fn v1(payload: T) -> Self {
        Self {
            version: PROTOCOL_VERSION_V1,
            payload,
        }
    }

    /// Unwraps `payload` when [`Self::version`] equals [`PROTOCOL_VERSION_V1`],
    /// returning [`WireError::UnsupportedVersion`] otherwise.
    pub fn into_v1(self) -> Result<T, WireError> {
        if self.version == PROTOCOL_VERSION_V1 {
            Ok(self.payload)
        } else {
            Err(WireError::UnsupportedVersion {
                found: self.version,
                supported: PROTOCOL_VERSION_V1,
            })
        }
    }
}

/// Uninhabited Serde helper type used by [`WireExtension`] for
/// [`ruthere_core::Never`].
///
/// Serializing `WireNever` is unreachable; deserializing it always fails
/// cleanly so untrusted wire input cannot smuggle an extension facet into a
/// schema that does not declare extensions.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum WireNever {}

impl Serialize for WireNever {
    fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match *self {}
    }
}

impl<'de> Deserialize<'de> for WireNever {
    fn deserialize<D>(_deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Err(serde::de::Error::custom(
            "unexpected extension facet for Never schema",
        ))
    }
}

/// Serialization and validation bridge for application-defined
/// [`ruthere_core::ExtensionFacet`] types.
///
/// `ruthere_wire` implements `WireExtension` out of the box for
/// [`ruthere_core::Never`]. Applications with custom extension facets can
/// either:
/// - use [`impl_wire_extension!`] when the facet and its [`ExtensionFacet::Kind`]
///   already implement [`Serialize`] and [`DeserializeOwned`], or
/// - implement `WireExtension` manually to decouple internal Rust types from
///   versioned wire DTOs and validate untrusted payloads in
///   [`Self::from_wire_value`] / [`Self::from_wire_kind`].
pub trait WireExtension: ExtensionFacet {
    /// Portable wire representation of an asserted extension facet value.
    type WireValue: Serialize + DeserializeOwned;
    /// Portable wire representation of an extension facet kind (used when
    /// clearing a facet).
    type WireKind: Serialize + DeserializeOwned;

    /// Converts an asserted extension facet into its wire representation.
    fn to_wire_value(&self) -> Self::WireValue;

    /// Converts and validates an untrusted wire extension value.
    fn from_wire_value(wire: Self::WireValue) -> Result<Self, WireError>;

    /// Converts an extension facet kind into its wire representation.
    fn to_wire_kind(kind: &Self::Kind) -> Self::WireKind;

    /// Converts and validates an untrusted wire extension kind.
    fn from_wire_kind(wire: Self::WireKind) -> Result<Self::Kind, WireError>;
}

impl WireExtension for Never {
    type WireValue = WireNever;
    type WireKind = WireNever;

    fn to_wire_value(&self) -> Self::WireValue {
        match *self {}
    }

    fn from_wire_value(wire: Self::WireValue) -> Result<Self, WireError> {
        match wire {}
    }

    fn to_wire_kind(kind: &Self::Kind) -> Self::WireKind {
        match *kind {}
    }

    fn from_wire_kind(wire: Self::WireKind) -> Result<Self::Kind, WireError> {
        match wire {}
    }
}

/// Implements [`WireExtension`] as a direct Serde passthrough for an
/// [`ruthere_core::ExtensionFacet`] whose value and [`ExtensionFacet::Kind`]
/// both implement [`serde::Serialize`] and [`serde::de::DeserializeOwned`].
///
/// No direct `ruthere_core` dependency is required when invoking this macro
/// from a downstream crate. To derive `Serialize` and `Deserialize` as shown
/// below, add Serde with its derive feature to your `Cargo.toml`:
///
/// ```toml
/// serde = { version = "1", default-features = false, features = ["derive"] }
/// ```
///
/// Use a manual [`WireExtension`] implementation instead when you want a
/// separate versioned wire DTO or custom untrusted-input validation.
///
/// # Example
///
/// ```
/// use ruthere::ExtensionFacet;
/// use ruthere_wire::{WireExtension, impl_wire_extension};
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
/// enum StatusKind {
///     Focus,
/// }
///
/// #[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
/// enum StatusFacet {
///     Focus(u32),
/// }
///
/// impl ExtensionFacet for StatusFacet {
///     type Kind = StatusKind;
///
///     fn kind(&self) -> Self::Kind {
///         match self {
///             Self::Focus(_) => StatusKind::Focus,
///         }
///     }
/// }
///
/// impl_wire_extension!(StatusFacet);
///
/// let facet = StatusFacet::Focus(7);
/// assert_eq!(StatusFacet::from_wire_value(facet.to_wire_value()).unwrap(), facet);
/// ```
#[macro_export]
macro_rules! impl_wire_extension {
    ($facet:ty) => {
        impl $crate::WireExtension for $facet {
            type WireValue = Self;
            type WireKind = Self::Kind;

            fn to_wire_value(&self) -> Self::WireValue {
                ::core::clone::Clone::clone(self)
            }

            fn from_wire_value(
                wire: Self::WireValue,
            ) -> ::core::result::Result<Self, $crate::WireError> {
                ::core::result::Result::Ok(wire)
            }

            fn to_wire_kind(kind: &Self::Kind) -> Self::WireKind {
                ::core::clone::Clone::clone(kind)
            }

            fn from_wire_kind(
                wire: Self::WireKind,
            ) -> ::core::result::Result<Self::Kind, $crate::WireError> {
                ::core::result::Result::Ok(wire)
            }
        }
    };
}
