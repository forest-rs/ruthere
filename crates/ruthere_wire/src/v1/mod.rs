// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Version 1 (`v1`) portable wire representations for `ruthere`.
//!
//! All types in this module correspond to [`PROTOCOL_VERSION_V1`](crate::PROTOCOL_VERSION_V1) and
//! should be wrapped in [`WireEnvelope::v1`](crate::WireEnvelope::v1) at top-level message
//! boundaries. Application schemas plug into these types through
//! [`ruthere_core::PresenceSchema`] without requiring schema marker types to
//! implement any Serde or standard library traits.
//!
//! # Main Entry Points
//!
//! - **Value DTOs:** [`WireAddress`], [`WireEntryKey`], [`WireTimestamp`],
//!   [`WireExpiry`], [`WireVisibility`], [`WireAvailability`], [`WireActivity`],
//!   [`WireFacet`], and [`WireFacetChange`].
//! - **State & roster DTOs:** [`WireUpdate`], [`WireSnapshot`], and
//!   server-projected [`WireSubjectSummary`].
//! - **Watch protocol DTOs:** [`WireWatchRequest`], [`WireWatchEvent`],
//!   [`WireBaseline`], [`WireDeltaBatch`], [`WatchPosition`], [`ViewToken`],
//!   and [`ResyncReason`].

mod core;
mod state;
mod watch;

pub use self::core::{
    WireActivity, WireAddress, WireAvailability, WireBuiltinFacet, WireBuiltinFacetKind,
    WireEntryKey, WireExpiry, WireFacet, WireFacetChange, WireFacetKind, WireSchemaAddress,
    WireSchemaEntryKey, WireTimestamp, WireVisibility,
};
pub use self::state::{WireSnapshot, WireSubjectSummary, WireUpdate};
pub use self::watch::{
    ResyncReason, ViewToken, WatchPosition, WireBaseline, WireChange, WireChangeKind,
    WireDeltaBatch, WireExpired, WireHidden, WireRetracted, WireSchemaWatchScope, WireWatchEvent,
    WireWatchRequest, WireWatchScope,
};
