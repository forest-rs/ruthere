// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use alloc::vec::Vec;

use ruthere_core::{ExtensionFacet, Never, PresenceUpdate, Timestamp};

use crate::{
    PresenceEntryKey, PublishOutcome, RetainedChanges, RetainedStatus, VisibilityPolicy,
    WatchScope, WatcherCursor,
};

/// Write-side ingest and lifecycle contract for a presence server.
///
/// This trait captures the narrow "server receives updates and advances local
/// lifecycle state" seam without taking ownership of transport, auth, or
/// richer query behavior.
pub trait PresenceIngress<S, C, R, I, V, E = Never>
where
    E: ExtensionFacet,
{
    /// Receives one presence update and returns its [`PublishOutcome`].
    fn receive(&mut self, update: PresenceUpdate<S, C, R, I, V, E>) -> PublishOutcome;

    /// Explicitly removes a stored entry before expiry, returning the assigned
    /// server-local sequence when an active entry existed.
    fn retract(&mut self, key: &PresenceEntryKey<S, C, R, I>) -> Option<u64>;

    /// Returns the most recently assigned server-local sequence.
    fn last_sequence(&self) -> u64;

    /// Applies expiry at `now` and returns how many entries were removed.
    fn expire(&mut self, now: Timestamp) -> usize;

    /// Receives multiple presence updates and returns each [`PublishOutcome`].
    fn receive_all<It>(&mut self, updates: It) -> Vec<PublishOutcome>
    where
        It: IntoIterator<Item = PresenceUpdate<S, C, R, I, V, E>>,
    {
        updates
            .into_iter()
            .map(|update| self.receive(update))
            .collect()
    }
}

/// Watch-side polling contract for a presence server.
///
/// This trait captures retained-change polling over server-local watcher
/// cursors without implying push delivery or observer identity.
pub trait PresenceWatch<S, C, R, I, V, E = Never>
where
    E: ExtensionFacet,
{
    /// Returns a watcher cursor that starts at the current retained-log floor.
    fn watcher_cursor(&self) -> WatcherCursor;

    /// Returns a watcher cursor positioned at the current sequence tail.
    fn watcher_cursor_from_current(&self) -> WatcherCursor;

    /// Returns the retained-log status for one watcher cursor.
    fn pending_status(&self, cursor: WatcherCursor) -> RetainedStatus;

    /// Returns the retained-log status for visible changes at one watcher
    /// cursor.
    fn pending_status_visible<P>(&self, cursor: WatcherCursor, visibility: &P) -> RetainedStatus
    where
        P: VisibilityPolicy<S, C, R, I, V>;

    /// Drains retained changes beyond the cursor and advances it to the
    /// server's current sequence tail, or returns a retained-gap error.
    fn poll(&self, cursor: &mut WatcherCursor) -> RetainedChanges<S, C, R, I, V, E>;

    /// Drains retained visible changes beyond the cursor and advances it to
    /// the server's current sequence tail, or returns a retained-gap error.
    ///
    /// A cursor tracks one logical visibility view; widening visibility
    /// permissions requires rebuilding baseline state before continuing
    /// incremental polling.
    fn poll_visible<P>(
        &self,
        cursor: &mut WatcherCursor,
        visibility: &P,
    ) -> RetainedChanges<S, C, R, I, V, E>
    where
        P: VisibilityPolicy<S, C, R, I, V>;

    /// Returns the retained-log status for changes matching `scope` at one
    /// watcher cursor.
    fn pending_status_scoped(
        &self,
        cursor: WatcherCursor,
        scope: &WatchScope<S, C>,
    ) -> RetainedStatus;

    /// Returns the retained-log status for visible changes matching `scope` at
    /// one watcher cursor.
    fn pending_status_visible_scoped<P>(
        &self,
        cursor: WatcherCursor,
        scope: &WatchScope<S, C>,
        visibility: &P,
    ) -> RetainedStatus
    where
        P: VisibilityPolicy<S, C, R, I, V>;

    /// Drains retained changes matching `scope` beyond the cursor and advances
    /// it to the server's current sequence tail, or returns a retained-gap
    /// error.
    ///
    /// A cursor tracks one logical watch scope; widening `scope` requires
    /// rebuilding baseline state before continuing incremental polling.
    fn poll_scoped(
        &self,
        cursor: &mut WatcherCursor,
        scope: &WatchScope<S, C>,
    ) -> RetainedChanges<S, C, R, I, V, E>;

    /// Drains retained visible changes matching `scope` beyond the cursor and
    /// advances it to the server's current sequence tail, or returns a
    /// retained-gap error.
    ///
    /// A cursor tracks one logical scope and visibility view; widening `scope`
    /// or visibility permissions requires rebuilding baseline state before
    /// continuing incremental polling.
    fn poll_visible_scoped<P>(
        &self,
        cursor: &mut WatcherCursor,
        scope: &WatchScope<S, C>,
        visibility: &P,
    ) -> RetainedChanges<S, C, R, I, V, E>
    where
        P: VisibilityPolicy<S, C, R, I, V>;
}
