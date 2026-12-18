// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use ruthere_core::PresenceSchema;

use crate::{InMemoryStore, RetainedChanges, RetainedStatus, SchemaWatchScope, VisibilityPolicy};

/// A local watcher cursor over retained store changes.
///
/// The cursor owns only a store sequence position. It does not own watcher
/// identity, filtering policy, push delivery, or async behavior.
///
/// # Where to Get One and How to Recover from Gaps
///
/// - Start at sequence `0` with [`Self::new`] (or at the current tail with
///   [`Self::from_sequence`] or
///   [`PresenceServer::watcher_cursor_from_current`](crate::PresenceServer::watcher_cursor_from_current)
///   after capturing an initial baseline via
///   [`InMemoryStore::snapshots_in_scope_visible`]).
/// - Poll incrementally with [`Self::poll`], [`Self::poll_visible`],
///   [`Self::poll_scoped`], [`Self::poll_visible_scoped`], or
///   [`Self::poll_visible_scoped_bounded`].
/// - If compaction has advanced past the cursor, polling returns
///   `Err(RetainedGap)` without moving the cursor. Recover by re-reading the
///   current baseline (`store.snapshots_in_scope_visible(scope, policy)`) and
///   calling [`Self::reset_to`] with `store.last_sequence()`.
///
/// A cursor tracks progress for one logical observer view (a fixed visibility
/// policy and watch scope). Because successful filtered polls advance the
/// cursor past excluded changes, widening the watch scope or granting broader
/// visibility permissions requires rebuilding baseline state from current
/// materialized snapshots before continuing incremental polling.
///
/// # Example
///
/// ```
/// use ruthere::{
///     Activity, Expiry, InMemoryStore, PresenceAddress, PresenceUpdate, RetainedGap, Schema,
///     Timestamp, Visibility, WatchScope, WatcherCursor, by_visibility_label,
/// };
///
/// type S = Schema<&'static str, &'static str, &'static str, &'static str, ()>;
///
/// let mut store = InMemoryStore::<S>::new();
/// let public = by_visibility_label(|v: &Visibility<()>| matches!(v, Visibility::Public));
/// let scope = WatchScope::Context("room-1");
///
/// // Capture initial baseline and position the cursor at the matching tail.
/// let _baseline = store.snapshots_in_scope_visible(&scope, &public);
/// let mut cursor = WatcherCursor::from_sequence(store.last_sequence());
///
/// store.publish(
///     PresenceUpdate::new(
///         PresenceAddress::new("alice", "room-1", Some("tab-1")),
///         "origin/1",
///         Visibility::Public,
///         Timestamp::new(10),
///         Expiry::Never,
///     )
///     .set_activity(Activity::Editing),
/// );
/// store.compact_changes_through(1);
///
/// // Compaction created a gap: rebuild baseline and reset the cursor.
/// match cursor.poll_visible_scoped(&store, &scope, &public) {
///     Ok(_) => unreachable!("sequence 1 was compacted"),
///     Err(RetainedGap { .. }) => {
///         let rebuilt = store.snapshots_in_scope_visible(&scope, &public);
///         assert_eq!(rebuilt.len(), 1);
///         cursor.reset_to(store.last_sequence());
///     }
/// }
/// assert_eq!(cursor.sequence(), 1);
/// ```
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct WatcherCursor {
    sequence: u64,
}

impl WatcherCursor {
    /// Creates a watcher cursor that starts at sequence `0`.
    #[must_use]
    pub const fn new() -> Self {
        Self { sequence: 0 }
    }

    /// Creates a watcher cursor that starts at the provided sequence.
    #[must_use]
    pub const fn from_sequence(sequence: u64) -> Self {
        Self { sequence }
    }

    /// Returns the currently retained sequence position.
    #[must_use]
    pub const fn sequence(self) -> u64 {
        self.sequence
    }

    /// Resets the cursor to an explicit sequence position.
    pub fn reset_to(&mut self, sequence: u64) {
        self.sequence = sequence;
    }

    /// Returns the retained-log status for this cursor.
    #[must_use]
    pub fn status<Sc>(self, store: &InMemoryStore<Sc>) -> RetainedStatus
    where
        Sc: PresenceSchema,
    {
        store.change_status_since(self.sequence)
    }

    /// Returns the retained-log status for visible changes at this cursor.
    #[must_use]
    pub fn status_visible<Sc, P>(self, store: &InMemoryStore<Sc>, visibility: &P) -> RetainedStatus
    where
        Sc: PresenceSchema,
        P: VisibilityPolicy<Sc>,
    {
        store.visible_change_status_since(self.sequence, visibility)
    }

    /// Drains retained changes beyond the cursor and advances it to the
    /// store's current sequence tail, or returns a retained-gap error without
    /// advancing the cursor.
    pub fn poll<Sc>(&mut self, store: &InMemoryStore<Sc>) -> RetainedChanges<Sc>
    where
        Sc: PresenceSchema,
    {
        let changes = store.changes_since(self.sequence)?;
        self.sequence = self.sequence.max(store.last_sequence());
        Ok(changes)
    }

    /// Drains retained visible changes beyond the cursor and advances it to
    /// the store's current sequence tail, or returns a retained-gap error
    /// without advancing the cursor.
    ///
    /// Advancing to `store.last_sequence()` rather than only the last visible
    /// change prevents compaction of non-visible traffic from forcing a
    /// spurious resync gap on an actively polling watcher. Because excluded
    /// changes are skipped, do not reuse the same cursor across a broader
    /// visibility policy without first rebuilding baseline state from
    /// materialized reads.
    pub fn poll_visible<Sc, P>(
        &mut self,
        store: &InMemoryStore<Sc>,
        visibility: &P,
    ) -> RetainedChanges<Sc>
    where
        Sc: PresenceSchema,
        P: VisibilityPolicy<Sc>,
    {
        let changes = store.changes_since_visible(self.sequence, visibility)?;
        self.sequence = self.sequence.max(store.last_sequence());
        Ok(changes)
    }

    /// Returns the retained-log status for changes matching `scope` at this
    /// cursor.
    #[must_use]
    pub fn status_scoped<Sc>(
        self,
        store: &InMemoryStore<Sc>,
        scope: &SchemaWatchScope<Sc>,
    ) -> RetainedStatus
    where
        Sc: PresenceSchema,
    {
        store.change_status_since_scoped(self.sequence, scope)
    }

    /// Returns the retained-log status for visible changes matching `scope` at
    /// this cursor.
    #[must_use]
    pub fn status_visible_scoped<Sc, P>(
        self,
        store: &InMemoryStore<Sc>,
        scope: &SchemaWatchScope<Sc>,
        visibility: &P,
    ) -> RetainedStatus
    where
        Sc: PresenceSchema,
        P: VisibilityPolicy<Sc>,
    {
        store.visible_change_status_since_scoped(self.sequence, scope, visibility)
    }

    /// Drains retained changes beyond the cursor that match `scope` and
    /// advances the cursor to the store's current sequence tail, or returns a
    /// retained-gap error without advancing the cursor.
    ///
    /// Because out-of-scope changes are skipped, widening `scope` requires
    /// rebuilding baseline state from materialized reads before continuing
    /// incremental polling.
    pub fn poll_scoped<Sc>(
        &mut self,
        store: &InMemoryStore<Sc>,
        scope: &SchemaWatchScope<Sc>,
    ) -> RetainedChanges<Sc>
    where
        Sc: PresenceSchema,
    {
        let changes = store.changes_since_scoped(self.sequence, scope)?;
        self.sequence = self.sequence.max(store.last_sequence());
        Ok(changes)
    }

    /// Drains retained visible changes beyond the cursor that match `scope` and
    /// advances the cursor to the store's current sequence tail, or returns a
    /// retained-gap error without advancing the cursor.
    ///
    /// Because out-of-scope and non-visible changes are skipped, widening
    /// `scope` or granting broader visibility permissions requires rebuilding
    /// baseline state from materialized reads before continuing incremental
    /// polling.
    pub fn poll_visible_scoped<Sc, P>(
        &mut self,
        store: &InMemoryStore<Sc>,
        scope: &SchemaWatchScope<Sc>,
        visibility: &P,
    ) -> RetainedChanges<Sc>
    where
        Sc: PresenceSchema,
        P: VisibilityPolicy<Sc>,
    {
        let changes = store.changes_since_visible_scoped(self.sequence, scope, visibility)?;
        self.sequence = self.sequence.max(store.last_sequence());
        Ok(changes)
    }

    /// Drains up to `max_changes` retained visible changes beyond the cursor
    /// that match `scope`, advancing the cursor to the last scanned sequence
    /// (or to the store tail when fewer than `max_changes` visible changes
    /// remain).
    ///
    /// Traversal stops as soon as `max_changes` visible changes are collected,
    /// avoiding quadratic rescanning during multi-batch catch-up.
    pub fn poll_visible_scoped_bounded<Sc, P>(
        &mut self,
        store: &InMemoryStore<Sc>,
        scope: &SchemaWatchScope<Sc>,
        visibility: &P,
        max_changes: usize,
    ) -> RetainedChanges<Sc>
    where
        Sc: PresenceSchema,
        P: VisibilityPolicy<Sc>,
    {
        let (changes, next_sequence) = store.changes_since_visible_scoped_bounded(
            self.sequence,
            scope,
            visibility,
            max_changes,
        )?;
        self.sequence = self.sequence.max(next_sequence);
        Ok(changes)
    }
}

impl From<u64> for WatcherCursor {
    fn from(sequence: u64) -> Self {
        Self::from_sequence(sequence)
    }
}

impl From<WatcherCursor> for u64 {
    fn from(cursor: WatcherCursor) -> Self {
        cursor.sequence()
    }
}
