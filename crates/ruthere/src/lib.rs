// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

#![no_std]

//! Scoped, time-sensitive presence runtime for Rust (`#![no_std]` + `alloc`).
//!
//! `ruthere` is the primary in-process crate for building presence-aware
//! applications. Most applications need only this crate; it re-exports all of
//! [`ruthere_core`] alongside the [`store`] and [`server`] modules:
//!
//! - [`ruthere_core`] re-exports: [`PresenceSchema`], [`Schema`],
//!   [`PresenceAddress`], [`Timestamp`], [`Expiry`], [`Visibility`], built-in
//!   facets ([`Availability`], [`Activity`], `LastSeen`), [`ExtensionFacet`],
//!   [`PresenceUpdate`], [`PresenceSnapshot`], and write-side
//!   [`PresenceBeacon`] / [`ExpiryPolicy`] helpers.
//! - [`store`]: [`InMemoryStore`] (indexed reduction, heartbeat coalescing,
//!   retraction, expiry, and compaction), visibility policies
//!   ([`VisibilityPolicy`], [`by_visibility_label`]), subject projections
//!   ([`SubjectPresenceSummary`], [`SubjectProjectionPolicy`],
//!   [`DefaultSubjectProjectionPolicy`]), scoped incremental polling
//!   ([`WatcherCursor`], [`WatchScope`], [`RetainedGap`]), and `O(1)`
//!   diagnostics ([`StoreStats`]).
//! - [`server`]: a thin process-local server seam ([`PresenceServer`],
//!   [`PresenceIngress`], [`PresenceWatch`]) over [`InMemoryStore`].
//!
//! For lightweight publishers that only construct [`PresenceUpdate`] values,
//! depend directly on [`ruthere_core`]. For versioned wire serialization and
//! cross-process watch/resync replication, add `ruthere_wire`.
//!
//! # Typical Workflow (Where Each Type Comes From)
//!
//! 1. **Define a schema:** implement [`PresenceSchema`] on a marker struct (or
//!    use [`Schema`] inline).
//! 2. **Publish & retract:** construct [`PresenceUpdate`]s (directly or with
//!    [`PresenceBeacon`]) and pass them to [`InMemoryStore::publish`] (or
//!    [`PresenceServer::receive`]). Remove active entries explicitly with
//!    [`InMemoryStore::retract`] using a [`PresenceEntryKey`].
//! 3. **Read raw truth or projected headlines:**
//!    - Per-`(address, origin)` truth: [`InMemoryStore::snapshot`],
//!      `snapshots_in_context`, `snapshots_for_subject`, `snapshots_in_scope`,
//!      and their `*_visible` counterparts taking a [`VisibilityPolicy`].
//!    - Subject-level summaries: [`InMemoryStore::subject_summary_in_context`],
//!      `subject_summaries_in_context`, `subject_summaries_for_subject`, and
//!      their `*_visible` / `*_with_policy` counterparts returning
//!      [`SubjectPresenceSummary`].
//! 4. **Watch incrementally:** obtain a [`WatcherCursor`] (from
//!    [`PresenceServer::watcher_cursor_from_current`] or
//!    [`WatcherCursor::from_sequence`]), choose a [`WatchScope`], and call
//!    [`WatcherCursor::poll_visible_scoped`] (or `poll_visible_scoped_bounded`).
//!    If compaction creates a [`RetainedGap`], rebuild from
//!    [`InMemoryStore::snapshots_in_scope_visible`] and reset the cursor to
//!    [`InMemoryStore::last_sequence`].
//! 5. **Drive expiry & compaction:** schedule [`InMemoryStore::expire`] from
//!    [`InMemoryStore::next_expiry`]. After processing a batch, trim history
//!    with [`InMemoryStore::compact_to_latest`] or [`InMemoryStore::discard_changes`].
//!    Monitor live gauges via [`InMemoryStore::stats`].
//!
//! # Example
//!
//! ```
//! use ruthere::{
//!     Activity, Availability, ExpiryPolicy, InMemoryStore, PresenceAddress, PresenceBeacon,
//!     PublishOutcome, Schema, Timestamp, Visibility, WatchScope, WatcherCursor,
//!     by_visibility_label,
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
//! let mut cursor = WatcherCursor::new();
//! let members_only = by_visibility_label(|vis: &Visibility<&'static str>| {
//!     matches!(vis, Visibility::Public | Visibility::Restricted("doc-members"))
//! });
//!
//! let outcome = store.publish(
//!     beacon
//!         .heartbeat_at(Timestamp::new(100))
//!         .set_availability(Availability::Available)
//!         .set_activity(Activity::Editing),
//! );
//! assert_eq!(outcome, PublishOutcome::Recorded(1));
//!
//! // Query a derived subject-level summary for one context.
//! let summary = store
//!     .subject_summary_in_context_visible(&"alice", &"doc-42", &members_only)
//!     .expect("alice is visible to doc-members");
//! assert_eq!(summary.activity, Some(Activity::Editing));
//! assert!(summary.dominant_snapshot().is_some());
//!
//! // Poll incremental changes scoped to "doc-42".
//! let changes = cursor
//!     .poll_visible_scoped(&store, &WatchScope::Context("doc-42"), &members_only)
//!     .expect("cursor has not lagged behind compaction");
//! assert_eq!(changes.len(), 1);
//! assert_eq!(cursor.sequence(), 1);
//!
//! // Heartbeats without semantic changes coalesce cleanly without advancing the log.
//! assert_eq!(
//!     store.publish(beacon.heartbeat_at(Timestamp::new(120))),
//!     PublishOutcome::Refreshed
//! );
//! assert_eq!(store.next_expiry(), Some(Timestamp::new(180)));
//!
//! // Inspect the local log before dropping history. The live entry survives.
//! let first = store.iter_changes_since(0).unwrap().next().unwrap();
//! assert_eq!(first.address(), beacon.address());
//! assert_eq!(store.discard_changes(), 1);
//! assert!(store.contains_key(&ruthere::PresenceEntryKey::from(&beacon)));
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
    DefaultSubjectProjectionPolicy, EntryView, InMemoryStore, LabelVisibilityPolicy,
    PresenceEntryKey, PublishOutcome, RefreshPolicy, RetainedChanges, RetainedGap, RetainedResult,
    RetainedStatus, SchemaEntryKey, SchemaWatchScope, StoreChange, StoreChangeKind, StoreExpired,
    StoreHidden, StoreRetracted, StoreStats, SubjectPresenceSummary, SubjectProjectionPolicy,
    VisibilityContext, VisibilityPolicy, WatchScope, WatcherCursor, by_visibility_label,
};
