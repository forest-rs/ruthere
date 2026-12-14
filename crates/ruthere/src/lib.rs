// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

#![no_std]

//! Scoped, time-sensitive presence runtime for Rust (`#![no_std]` + `alloc`).
//!
//! `ruthere` is the primary in-process crate for building presence-aware
//! applications. It combines:
//!
//! - [`ruthere_core`] re-exports: schemas, addresses, facets, updates,
//!   snapshots, and write-side [`PresenceBeacon`] helpers.
//! - [`store`]: in-memory reduction, secondary indices, expiry execution,
//!   visibility-filtered queries, subject projections, diagnostics, and local
//!   watcher cursors.
//! - [`server`]: a small process-local server seam (`PresenceServer`,
//!   `PresenceIngress`, `PresenceWatch`) over [`InMemoryStore`].
//!
//! Versioned wire representations and cross-process watch/resync replication
//! live in the separate `ruthere_wire` crate so `ruthere` remains free of
//! serialization and networking dependencies.
//!
//! # Example
//!
//! ```
//! use ruthere::{
//!     Activity, Availability, ExpiryPolicy, InMemoryStore, PresenceAddress, PresenceBeacon,
//!     PublishOutcome, Schema, Timestamp, Visibility,
//! };
//!
//! type DocSchema = Schema<&'static str, &'static str, &'static str, &'static str, &'static str>;
//!
//! let beacon = PresenceBeacon::<DocSchema>::new(
//!     PresenceAddress::new("alice", "doc-42", Some("browser-tab")),
//!     "session/browser",
//! )
//! .with_visibility(Visibility::Restricted("doc-members"))
//! .with_expiry_policy(ExpiryPolicy::After(60));
//!
//! let mut store = InMemoryStore::<DocSchema>::new();
//! let outcome = store.publish(
//!     beacon
//!         .heartbeat_at(Timestamp::new(100))
//!         .set_availability(Availability::Available)
//!         .set_activity(Activity::Editing),
//! );
//!
//! assert_eq!(outcome, PublishOutcome::Recorded(1));
//! assert!(store.subject_summary_in_context(&"alice", &"doc-42").is_some());
//! ```

extern crate alloc;

pub use ruthere_core;
pub use ruthere_core::{
    Activity, Availability, BuiltinFacet, BuiltinFacetKind, Expiry, ExpiryPolicy, ExtensionFacet,
    FacetChange, Never, PresenceAddress, PresenceBeacon, PresenceFacet, PresenceFacetKind,
    PresenceKey, PresenceSchema, PresenceSnapshot, PresenceUpdate, Schema, SchemaAddress,
    Timestamp, Visibility, beacon,
};

pub mod server;
pub mod store;

pub use server::{PresenceIngress, PresenceServer, PresenceWatch};
pub use store::{
    DefaultSubjectProjectionPolicy, InMemoryStore, LabelVisibilityPolicy, PresenceEntryKey,
    PublishOutcome, RetainedChanges, RetainedGap, RetainedResult, RetainedStatus, SchemaEntryKey,
    SchemaWatchScope, StoreChange, StoreChangeKind, StoreExpired, StoreHidden, StoreRetracted,
    StoreStats, SubjectPresenceSummary, SubjectProjectionPolicy, VisibilityContext,
    VisibilityPolicy, WatchScope, WatcherCursor, by_visibility_label,
};
