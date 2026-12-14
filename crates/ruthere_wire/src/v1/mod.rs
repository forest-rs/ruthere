// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Version 1 (`v1`) portable wire representations for `ruthere`.
//!
//! All types in this module correspond to [`crate::PROTOCOL_VERSION_V1`].
//! Application schemas plug into these types through [`ruthere_core::PresenceSchema`]
//! without requiring schema marker types to implement any Serde or standard
//! library traits.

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
