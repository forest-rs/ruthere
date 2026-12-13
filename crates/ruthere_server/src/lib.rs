// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

#![no_std]

//! Process-local server seam for `ruthere`.
//!
//! `ruthere_server` receives presence updates, manages expiry against an
//! internal store, and provides watcher polling helpers. It intentionally does
//! not own transport, authentication, or push delivery.
//!
//! The crate also exposes narrow `PresenceIngress` and `PresenceWatch`
//! contracts for runtimes that want the current server seam without depending
//! on the concrete `PresenceServer` type directly.

extern crate alloc;

use alloc::vec::Vec;

use ruthere_core::{ExtensionFacet, Never, PresenceKey, PresenceUpdate, Timestamp};
use ruthere_store::InMemoryStore;
pub use ruthere_store::{
    LabelVisibilityPolicy, PresenceEntryKey, PublishOutcome, RetainedChanges, RetainedGap,
    RetainedResult, RetainedStatus, StoreChange, StoreChangeKind, StoreExpired, StoreHidden,
    StoreRetracted, StoreStats, VisibilityContext, VisibilityPolicy, WatchScope, WatcherCursor,
    by_visibility_label,
};
mod traits;
pub use traits::{PresenceIngress, PresenceWatch};

/// A small process-local server over an internal in-memory store.
#[derive(Clone, Debug)]
pub struct PresenceServer<S, C, R, I, V, E = Never>
where
    S: PresenceKey,
    C: PresenceKey,
    R: PresenceKey,
    I: PresenceKey,
    V: Clone + PartialEq,
    E: ExtensionFacet,
{
    store: InMemoryStore<S, C, R, I, V, E>,
}

impl<S, C, R, I, V, E> Default for PresenceServer<S, C, R, I, V, E>
where
    S: PresenceKey,
    C: PresenceKey,
    R: PresenceKey,
    I: PresenceKey,
    V: Clone + PartialEq,
    E: ExtensionFacet,
{
    fn default() -> Self {
        Self {
            store: InMemoryStore::default(),
        }
    }
}

impl<S, C, R, I, V, E> PresenceServer<S, C, R, I, V, E>
where
    S: PresenceKey,
    C: PresenceKey,
    R: PresenceKey,
    I: PresenceKey,
    V: Clone + PartialEq,
    E: ExtensionFacet,
{
    /// Creates an empty process-local server.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the number of stored entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.store.len()
    }

    /// Returns `true` when the server currently has no stored entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.store.is_empty()
    }

    /// Returns the most recently assigned store sequence.
    #[must_use]
    pub const fn last_sequence(&self) -> u64 {
        self.store.last_sequence()
    }

    /// Returns the oldest cursor position that can still be queried exactly
    /// against the retained change log.
    #[must_use]
    pub const fn retained_floor_sequence(&self) -> u64 {
        self.store.retained_floor_sequence()
    }

    /// Returns the earliest finite expiry deadline among stored entries, if
    /// any.
    #[must_use]
    pub fn next_expiry(&self) -> Option<Timestamp> {
        self.store.next_expiry()
    }

    /// Returns point-in-time diagnostic gauges and cumulative lifecycle
    /// counters for the underlying store.
    #[must_use]
    pub fn stats(&self) -> StoreStats {
        self.store.stats()
    }

    /// Returns a read-only view of the underlying store.
    #[must_use]
    pub const fn store(&self) -> &InMemoryStore<S, C, R, I, V, E> {
        &self.store
    }

    /// Consumes the server and returns the underlying store.
    #[must_use]
    pub fn into_store(self) -> InMemoryStore<S, C, R, I, V, E> {
        self.store
    }

    /// Receives one presence update and returns its [`PublishOutcome`].
    pub fn receive(&mut self, update: PresenceUpdate<S, C, R, I, V, E>) -> PublishOutcome {
        self.store.publish(update)
    }

    /// Receives multiple presence updates and returns each [`PublishOutcome`].
    #[must_use]
    pub fn receive_all<It>(&mut self, updates: It) -> Vec<PublishOutcome>
    where
        It: IntoIterator<Item = PresenceUpdate<S, C, R, I, V, E>>,
    {
        updates
            .into_iter()
            .map(|update| self.receive(update))
            .collect()
    }

    /// Explicitly removes a stored entry before expiry, returning the assigned
    /// sequence when an active entry existed.
    pub fn retract(&mut self, key: &PresenceEntryKey<S, C, R, I>) -> Option<u64> {
        self.store.retract(key)
    }

    /// Applies expiry and returns how many entries were removed.
    pub fn expire(&mut self, now: Timestamp) -> usize {
        self.store.expire(now)
    }

    /// Compacts retained changes with `sequence <= through` and returns how
    /// many retained changes were removed.
    pub fn compact_changes_through(&mut self, through: u64) -> usize {
        self.store.compact_changes_through(through)
    }

    /// Returns a watcher cursor that starts at the current retained-log floor.
    #[must_use]
    pub const fn watcher_cursor(&self) -> WatcherCursor {
        WatcherCursor::from_sequence(self.retained_floor_sequence())
    }

    /// Returns a watcher cursor positioned at the current sequence tail.
    #[must_use]
    pub const fn watcher_cursor_from_current(&self) -> WatcherCursor {
        WatcherCursor::from_sequence(self.last_sequence())
    }

    /// Returns the retained-log status for one watcher cursor.
    #[must_use]
    pub fn pending_status(&self, cursor: WatcherCursor) -> RetainedStatus {
        cursor.status(&self.store)
    }

    /// Returns the retained-log status for visible changes at one watcher
    /// cursor.
    #[must_use]
    pub fn pending_status_visible<P>(&self, cursor: WatcherCursor, visibility: &P) -> RetainedStatus
    where
        P: VisibilityPolicy<S, C, R, I, V>,
    {
        cursor.status_visible(&self.store, visibility)
    }

    /// Drains retained changes beyond the cursor and advances it, or returns a
    /// retained-gap error.
    pub fn poll(&self, cursor: &mut WatcherCursor) -> RetainedChanges<S, C, R, I, V, E> {
        cursor.poll(&self.store)
    }

    /// Drains retained visible changes beyond the cursor and advances it to
    /// the server's current sequence tail, or returns a retained-gap error.
    ///
    /// A cursor tracks one logical visibility view; widening visibility
    /// permissions requires rebuilding baseline state before continuing
    /// incremental polling.
    pub fn poll_visible<P>(
        &self,
        cursor: &mut WatcherCursor,
        visibility: &P,
    ) -> RetainedChanges<S, C, R, I, V, E>
    where
        P: VisibilityPolicy<S, C, R, I, V>,
    {
        cursor.poll_visible(&self.store, visibility)
    }

    /// Returns the retained-log status for changes matching `scope` at one
    /// watcher cursor.
    #[must_use]
    pub fn pending_status_scoped(
        &self,
        cursor: WatcherCursor,
        scope: &WatchScope<S, C>,
    ) -> RetainedStatus {
        cursor.status_scoped(&self.store, scope)
    }

    /// Returns the retained-log status for visible changes matching `scope` at
    /// one watcher cursor.
    #[must_use]
    pub fn pending_status_visible_scoped<P>(
        &self,
        cursor: WatcherCursor,
        scope: &WatchScope<S, C>,
        visibility: &P,
    ) -> RetainedStatus
    where
        P: VisibilityPolicy<S, C, R, I, V>,
    {
        cursor.status_visible_scoped(&self.store, scope, visibility)
    }

    /// Drains retained changes matching `scope` beyond the cursor and advances
    /// it to the server's current sequence tail, or returns a retained-gap
    /// error.
    ///
    /// A cursor tracks one logical watch scope; widening `scope` requires
    /// rebuilding baseline state before continuing incremental polling.
    pub fn poll_scoped(
        &self,
        cursor: &mut WatcherCursor,
        scope: &WatchScope<S, C>,
    ) -> RetainedChanges<S, C, R, I, V, E> {
        cursor.poll_scoped(&self.store, scope)
    }

    /// Drains retained visible changes matching `scope` beyond the cursor and
    /// advances it to the server's current sequence tail, or returns a
    /// retained-gap error.
    ///
    /// A cursor tracks one logical scope and visibility view; widening `scope`
    /// or visibility permissions requires rebuilding baseline state before
    /// continuing incremental polling.
    pub fn poll_visible_scoped<P>(
        &self,
        cursor: &mut WatcherCursor,
        scope: &WatchScope<S, C>,
        visibility: &P,
    ) -> RetainedChanges<S, C, R, I, V, E>
    where
        P: VisibilityPolicy<S, C, R, I, V>,
    {
        cursor.poll_visible_scoped(&self.store, scope, visibility)
    }
}

impl<S, C, R, I, V, E> PresenceIngress<S, C, R, I, V, E> for PresenceServer<S, C, R, I, V, E>
where
    S: PresenceKey,
    C: PresenceKey,
    R: PresenceKey,
    I: PresenceKey,
    V: Clone + PartialEq,
    E: ExtensionFacet,
{
    fn receive(&mut self, update: PresenceUpdate<S, C, R, I, V, E>) -> PublishOutcome {
        Self::receive(self, update)
    }

    fn retract(&mut self, key: &PresenceEntryKey<S, C, R, I>) -> Option<u64> {
        Self::retract(self, key)
    }

    fn last_sequence(&self) -> u64 {
        Self::last_sequence(self)
    }

    fn expire(&mut self, now: Timestamp) -> usize {
        Self::expire(self, now)
    }
}

impl<S, C, R, I, V, E> PresenceWatch<S, C, R, I, V, E> for PresenceServer<S, C, R, I, V, E>
where
    S: PresenceKey,
    C: PresenceKey,
    R: PresenceKey,
    I: PresenceKey,
    V: Clone + PartialEq,
    E: ExtensionFacet,
{
    fn watcher_cursor(&self) -> WatcherCursor {
        Self::watcher_cursor(self)
    }

    fn watcher_cursor_from_current(&self) -> WatcherCursor {
        Self::watcher_cursor_from_current(self)
    }

    fn pending_status(&self, cursor: WatcherCursor) -> RetainedStatus {
        Self::pending_status(self, cursor)
    }

    fn pending_status_visible<P>(&self, cursor: WatcherCursor, visibility: &P) -> RetainedStatus
    where
        P: VisibilityPolicy<S, C, R, I, V>,
    {
        Self::pending_status_visible(self, cursor, visibility)
    }

    fn poll(&self, cursor: &mut WatcherCursor) -> RetainedChanges<S, C, R, I, V, E> {
        Self::poll(self, cursor)
    }

    fn poll_visible<P>(
        &self,
        cursor: &mut WatcherCursor,
        visibility: &P,
    ) -> RetainedChanges<S, C, R, I, V, E>
    where
        P: VisibilityPolicy<S, C, R, I, V>,
    {
        Self::poll_visible(self, cursor, visibility)
    }

    fn pending_status_scoped(
        &self,
        cursor: WatcherCursor,
        scope: &WatchScope<S, C>,
    ) -> RetainedStatus {
        Self::pending_status_scoped(self, cursor, scope)
    }

    fn pending_status_visible_scoped<P>(
        &self,
        cursor: WatcherCursor,
        scope: &WatchScope<S, C>,
        visibility: &P,
    ) -> RetainedStatus
    where
        P: VisibilityPolicy<S, C, R, I, V>,
    {
        Self::pending_status_visible_scoped(self, cursor, scope, visibility)
    }

    fn poll_scoped(
        &self,
        cursor: &mut WatcherCursor,
        scope: &WatchScope<S, C>,
    ) -> RetainedChanges<S, C, R, I, V, E> {
        Self::poll_scoped(self, cursor, scope)
    }

    fn poll_visible_scoped<P>(
        &self,
        cursor: &mut WatcherCursor,
        scope: &WatchScope<S, C>,
        visibility: &P,
    ) -> RetainedChanges<S, C, R, I, V, E>
    where
        P: VisibilityPolicy<S, C, R, I, V>,
    {
        Self::poll_visible_scoped(self, cursor, scope, visibility)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        PresenceEntryKey, PresenceIngress, PresenceServer, PresenceWatch, PublishOutcome,
        RetainedStatus, StoreChangeKind, StoreRetracted,
    };
    use ruthere_core::{
        Activity, Availability, Expiry, PresenceAddress, PresenceUpdate, Timestamp, Visibility,
    };

    fn receive_through_ingress<S>(
        server: &mut S,
        update: PresenceUpdate<u64, u64, u64, u64, &'static str>,
    ) -> PublishOutcome
    where
        S: PresenceIngress<u64, u64, u64, u64, &'static str>,
    {
        server.receive(update)
    }

    fn retract_through_ingress<S>(
        server: &mut S,
        key: &PresenceEntryKey<u64, u64, u64, u64>,
    ) -> Option<u64>
    where
        S: PresenceIngress<u64, u64, u64, u64, &'static str>,
    {
        server.retract(key)
    }

    fn poll_visible_through_watch<S, P>(
        server: &S,
        cursor: &mut super::WatcherCursor,
        visibility: &P,
    ) -> super::RetainedChanges<u64, u64, u64, u64, &'static str>
    where
        S: PresenceWatch<u64, u64, u64, u64, &'static str>,
        P: super::VisibilityPolicy<u64, u64, u64, u64, &'static str>,
    {
        server.poll_visible(cursor, visibility)
    }

    #[test]
    fn server_receives_updates_and_expires_entries() {
        let mut server = PresenceServer::<u64, u64, u64, u64, &'static str>::new();

        let outcome = receive_through_ingress(
            &mut server,
            PresenceUpdate::new(
                PresenceAddress::new(7, 9, Some(3)),
                11,
                Visibility::Restricted("members"),
                Timestamp::new(100),
                Expiry::At(Timestamp::new(160)),
            )
            .set_availability(Availability::Available),
        );

        assert_eq!(outcome, PublishOutcome::Recorded(1));
        assert_eq!(server.len(), 1);
        assert_eq!(server.last_sequence(), 1);

        let removed = server.expire(Timestamp::new(160));

        assert_eq!(removed, 1);
        assert!(server.is_empty());
        assert_eq!(server.last_sequence(), 2);
    }

    #[test]
    fn server_polls_visible_changes_through_watchers() {
        let mut server = PresenceServer::<u64, u64, u64, u64, &'static str>::new();
        let member_view = super::by_visibility_label(|visibility: &Visibility<&'static str>| {
            matches!(
                visibility,
                Visibility::Public | Visibility::Restricted("members")
            )
        });
        let public_only = super::by_visibility_label(|visibility: &Visibility<&'static str>| {
            matches!(visibility, Visibility::Public)
        });

        receive_through_ingress(
            &mut server,
            PresenceUpdate::new(
                PresenceAddress::new(7, 9, Some(3)),
                11,
                Visibility::Restricted("members"),
                Timestamp::new(100),
                Expiry::At(Timestamp::new(160)),
            )
            .set_activity(Activity::Editing),
        );
        receive_through_ingress(
            &mut server,
            PresenceUpdate::new(
                PresenceAddress::new(8, 9, Some(4)),
                12,
                Visibility::Public,
                Timestamp::new(101),
                Expiry::Never,
            )
            .set_availability(Availability::Available),
        );

        let mut member_cursor =
            <PresenceServer<u64, u64, u64, u64, &'static str> as PresenceWatch<
                u64,
                u64,
                u64,
                u64,
                &'static str,
            >>::watcher_cursor(&server);
        let mut public_cursor = server.watcher_cursor();

        assert!(matches!(
            <PresenceServer<u64, u64, u64, u64, &'static str> as PresenceWatch<
                u64,
                u64,
                u64,
                u64,
                &'static str,
            >>::pending_status_visible(&server, member_cursor, &member_view),
            RetainedStatus::Pending
        ));
        assert!(matches!(
            server.pending_status_visible(public_cursor, &public_only),
            RetainedStatus::Pending
        ));

        let member_changes = poll_visible_through_watch(&server, &mut member_cursor, &member_view)
            .expect("visible changes should be queryable");
        let public_changes = server
            .poll_visible(&mut public_cursor, &public_only)
            .expect("visible changes should be queryable");

        assert_eq!(member_changes.len(), 2);
        assert_eq!(public_changes.len(), 1);
        assert_eq!(member_cursor.sequence(), 2);
        assert_eq!(public_cursor.sequence(), 2);
        assert!(matches!(
            server.pending_status_visible(member_cursor, &member_view),
            RetainedStatus::UpToDate
        ));
        assert!(matches!(
            server.pending_status_visible(public_cursor, &public_only),
            RetainedStatus::UpToDate
        ));
    }

    #[test]
    fn watcher_cursor_from_current_starts_at_tail() {
        let mut server = PresenceServer::<u64, u64, u64, u64, ()>::new();

        server.receive(
            PresenceUpdate::new(
                PresenceAddress::new(7, 9, Some(3)),
                11,
                Visibility::Public,
                Timestamp::new(100),
                Expiry::Never,
            )
            .set_activity(Activity::Observing),
        );

        let mut cursor = server.watcher_cursor_from_current();
        let changes = server
            .poll(&mut cursor)
            .expect("tail cursor should be queryable");

        assert!(changes.is_empty());
        assert_eq!(cursor.sequence(), 1);
    }

    #[test]
    fn server_retracts_entries_through_ingress() {
        let mut server = PresenceServer::<u64, u64, u64, u64, &'static str>::new();
        let address = PresenceAddress::new(7, 9, Some(3));
        let key = PresenceEntryKey::new(address.clone(), 11);

        let outcome = receive_through_ingress(
            &mut server,
            PresenceUpdate::new(
                address,
                11,
                Visibility::Restricted("members"),
                Timestamp::new(100),
                Expiry::Never,
            )
            .set_activity(Activity::Acting),
        );
        assert_eq!(outcome, PublishOutcome::Recorded(1));

        let retracted = retract_through_ingress(&mut server, &key);
        assert_eq!(retracted, Some(2));
        assert!(server.is_empty());

        let mut cursor = server.watcher_cursor();
        let changes = server
            .poll(&mut cursor)
            .expect("changes should be queryable");
        assert_eq!(changes.len(), 2);
        assert!(matches!(
            &changes[1].kind,
            StoreChangeKind::Retracted(StoreRetracted {
                key: retracted_key,
                visibility: Visibility::Restricted("members"),
            }) if retracted_key == &key
        ));
    }

    #[test]
    fn watcher_cursor_starts_at_retained_floor() {
        let mut server = PresenceServer::<u64, u64, u64, u64, ()>::new();
        let activities = [Activity::Observing, Activity::Navigating, Activity::Editing];

        for (index, activity) in activities.into_iter().enumerate() {
            let observed_at = (index as u64) + 1;
            server.receive(
                PresenceUpdate::new(
                    PresenceAddress::new(7, 9, Some(3)),
                    11,
                    Visibility::Public,
                    Timestamp::new(observed_at),
                    Expiry::Never,
                )
                .set_activity(activity),
            );
        }

        server.compact_changes_through(2);

        let mut cursor = server.watcher_cursor();
        let changes = server
            .poll(&mut cursor)
            .expect("floor cursor should be queryable");

        assert_eq!(cursor.sequence(), 3);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].sequence, 3);
    }

    #[test]
    fn server_surfaces_gap_after_compaction() {
        let mut server = PresenceServer::<u64, u64, u64, u64, ()>::new();
        let activities = [Activity::Observing, Activity::Navigating, Activity::Editing];

        for (index, activity) in activities.into_iter().enumerate() {
            let observed_at = (index as u64) + 1;
            server.receive(
                PresenceUpdate::new(
                    PresenceAddress::new(7, 9, Some(3)),
                    11,
                    Visibility::Public,
                    Timestamp::new(observed_at),
                    Expiry::Never,
                )
                .set_activity(activity),
            );
        }

        let removed = server.store.compact_changes_through(2);
        assert_eq!(removed, 2);

        let mut cursor = super::WatcherCursor::from_sequence(1);
        assert!(matches!(
            server.pending_status(cursor),
            RetainedStatus::Gap(_)
        ));

        let gap = server
            .poll(&mut cursor)
            .expect_err("compaction should surface a gap");
        let baseline = server
            .store()
            .subject_summary_in_context(&7, &9)
            .expect("baseline summary should still be available");
        assert_eq!(baseline.resources.len(), 1);

        cursor.reset_to(gap.last_sequence);
        let changes = server
            .poll(&mut cursor)
            .expect("cursor should be queryable after baseline rebuild");

        assert!(changes.is_empty());
    }

    #[test]
    fn server_exposes_next_expiry_and_scoped_polling() {
        let mut server = PresenceServer::<u64, u64, u64, u64, &'static str>::new();
        assert_eq!(server.next_expiry(), None);

        server.receive(
            PresenceUpdate::new(
                PresenceAddress::new(1, 10, Some(1)),
                100,
                Visibility::Public,
                Timestamp::new(5),
                Expiry::At(Timestamp::new(50)),
            )
            .set_activity(Activity::Editing),
        );
        server.receive(
            PresenceUpdate::new(
                PresenceAddress::new(2, 20, Some(2)),
                101,
                Visibility::Public,
                Timestamp::new(6),
                Expiry::At(Timestamp::new(30)),
            )
            .set_activity(Activity::Acting),
        );

        assert_eq!(server.next_expiry(), Some(Timestamp::new(30)));

        let scope = super::WatchScope::Context(10);
        let mut cursor = server.watcher_cursor();
        assert!(matches!(
            server.pending_status_scoped(cursor, &scope),
            RetainedStatus::Pending
        ));
        let changes = server
            .poll_scoped(&mut cursor, &scope)
            .expect("scoped server poll should succeed");
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].sequence, 1);
        assert_eq!(cursor.sequence(), 2);

        let stats = server.stats();
        assert_eq!(stats.active_entries, 2);
        assert_eq!(stats.active_contexts, 2);
        assert_eq!(stats.active_subjects, 2);
        assert_eq!(stats.expiring_entries, 2);
        assert_eq!(stats.recorded_publishes, 2);
        assert_eq!(stats.last_sequence, 2);
    }
}
