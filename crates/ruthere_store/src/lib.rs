// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

#![no_std]

//! In-memory runtime store for `ruthere` presence updates.
//!
//! `ruthere_store` owns sequencing, reduction, and expiry for a local store.
//! It also provides local watcher cursors over the retained change log without
//! taking ownership of push delivery, watcher identity, or transport
//! integration. Per-resource, per-origin snapshots remain the canonical stored
//! truth; subject summaries are derived projections over those snapshots.

extern crate alloc;

use alloc::vec::Vec;
use hashbrown::{HashMap, HashSet, hash_map::Entry};
mod change;
mod cursor;
mod projection;
mod retained;
mod visibility;

pub use change::{StoreChange, StoreChangeKind, StoreExpired, StoreHidden, StoreRetracted};
pub use cursor::WatcherCursor;
pub use projection::{
    DefaultSubjectProjectionPolicy, SubjectPresenceSummary, SubjectProjectionPolicy,
};
use projection::{SequencedSnapshot, group_snapshots_by_subject, summarize_subject};
pub use retained::{RetainedGap, RetainedResult, RetainedStatus};
use ruthere_core::{
    BuiltinFacet, Expiry, ExtensionFacet, FacetChange, Never, PresenceAddress, PresenceFacet,
    PresenceFacetKind, PresenceKey, PresenceSnapshot, PresenceUpdate, Timestamp, Visibility,
};
pub use visibility::{
    LabelVisibilityPolicy, VisibilityContext, VisibilityPolicy, by_visibility_label,
};

/// Outcome of publishing one [`PresenceUpdate`] into an [`InMemoryStore`].
///
/// Separating recorded transitions from liveness-only refreshes and stale
/// observations keeps heartbeat traffic from flooding the retained change log
/// while preventing out-of-order updates from rewinding newer state.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PublishOutcome {
    /// The update created an entry or changed its visibility or non-liveness
    /// facets, and was appended to the retained change log at this sequence.
    Recorded(u64),
    /// The update refreshed an existing entry's liveness metadata
    /// (`observed_at`, `expiry`, and/or `LastSeen`) without changing visibility
    /// or any other facet.
    ///
    /// Stored state was updated in place without incrementing the store
    /// sequence or appending a retained change record.
    Refreshed,
    /// The update was ignored because its `observed_at` timestamp was strictly
    /// older than the existing entry's `observed_at`.
    ///
    /// Stored state and the retained change log were left untouched.
    IgnoredStale,
}

impl PublishOutcome {
    /// Returns the store sequence assigned when the update was recorded.
    #[must_use]
    pub const fn sequence(self) -> Option<u64> {
        match self {
            Self::Recorded(sequence) => Some(sequence),
            Self::Refreshed | Self::IgnoredStale => None,
        }
    }

    /// Returns `true` when the update was recorded in the retained change log.
    #[must_use]
    pub const fn is_recorded(self) -> bool {
        matches!(self, Self::Recorded(..))
    }

    /// Returns `true` when the update refreshed liveness in place without
    /// appending to the retained change log.
    #[must_use]
    pub const fn is_refreshed(self) -> bool {
        matches!(self, Self::Refreshed)
    }

    /// Returns `true` when the update was ignored as stale.
    #[must_use]
    pub const fn is_ignored_stale(self) -> bool {
        matches!(self, Self::IgnoredStale)
    }
}

/// A fully qualified key for one stored presence entry.
///
/// `ruthere_store` stores state per addressed scope and origin so concurrent
/// publishers do not overwrite one another accidentally.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PresenceEntryKey<S, C, R, I> {
    /// The addressed presence scope.
    pub address: PresenceAddress<S, C, R>,
    /// The origin that produced the stored facts.
    pub origin: I,
}

impl<S, C, R, I> PresenceEntryKey<S, C, R, I> {
    /// Creates a new store entry key.
    #[must_use]
    pub const fn new(address: PresenceAddress<S, C, R>, origin: I) -> Self {
        Self { address, origin }
    }
}

/// A retained-log change query over one store.
pub type RetainedChanges<S, C, R, I, V, E = Never> =
    RetainedResult<Vec<StoreChange<S, C, R, I, V, E>>>;

#[derive(Clone, Debug)]
struct SnapshotState<V, E>
where
    E: ExtensionFacet,
{
    visibility: Visibility<V>,
    observed_at: Timestamp,
    expiry: Expiry,
    /// Store sequence of the most recent recorded semantic change on this
    /// entry (untouched by coalesced liveness refreshes).
    last_recorded_sequence: u64,
    /// Stored in deterministic first-insertion order so snapshot equality and
    /// materialization order never drift across resizes or coalesced updates.
    facets: Vec<(PresenceFacetKind<E::Kind>, PresenceFacet<E>)>,
}

impl<V, E> SnapshotState<V, E>
where
    V: Clone + PartialEq,
    E: ExtensionFacet,
{
    fn new(
        visibility: Visibility<V>,
        observed_at: Timestamp,
        expiry: Expiry,
        recorded_sequence: u64,
    ) -> Self {
        Self {
            visibility,
            observed_at,
            expiry,
            last_recorded_sequence: recorded_sequence,
            facets: Vec::new(),
        }
    }

    fn facet(&self, kind: &PresenceFacetKind<E::Kind>) -> Option<&PresenceFacet<E>> {
        self.facets
            .iter()
            .find_map(|(stored_kind, facet)| (stored_kind == kind).then_some(facet))
    }

    fn contains_facet(&self, kind: &PresenceFacetKind<E::Kind>) -> bool {
        self.facets
            .iter()
            .any(|(stored_kind, _)| stored_kind == kind)
    }

    fn upsert_facet(&mut self, kind: PresenceFacetKind<E::Kind>, facet: PresenceFacet<E>) {
        if let Some((_, existing)) = self
            .facets
            .iter_mut()
            .find(|(stored_kind, _)| *stored_kind == kind)
        {
            *existing = facet;
        } else {
            self.facets.push((kind, facet));
        }
    }

    fn remove_facet(&mut self, kind: &PresenceFacetKind<E::Kind>) {
        if let Some(index) = self
            .facets
            .iter()
            .position(|(stored_kind, _)| stored_kind == kind)
        {
            self.facets.remove(index);
        }
    }

    fn is_semantic_update(&self, visibility: &Visibility<V>, changes: &[FacetChange<E>]) -> bool {
        if &self.visibility != visibility {
            return true;
        }

        if changes.len() <= 1 {
            return changes
                .first()
                .is_some_and(|change| self.is_semantic_change(change));
        }

        let mut seen_kinds = HashSet::with_capacity(changes.len());
        for change in changes.iter().rev() {
            let kind = facet_change_kind(change);
            if !seen_kinds.insert(kind) {
                continue;
            }
            if self.is_semantic_change(change) {
                return true;
            }
        }

        false
    }

    fn is_semantic_change(&self, change: &FacetChange<E>) -> bool {
        match change {
            FacetChange::Set(PresenceFacet::Builtin(BuiltinFacet::LastSeen(..))) => false,
            FacetChange::Set(facet) => {
                let kind = facet.kind();
                self.facet(&kind) != Some(facet)
            }
            FacetChange::Clear(kind) => self.contains_facet(kind),
        }
    }

    fn apply_update(
        &mut self,
        visibility: Visibility<V>,
        observed_at: Timestamp,
        expiry: Expiry,
        recorded_sequence: u64,
        changes: Vec<FacetChange<E>>,
    ) {
        self.visibility = visibility;
        self.observed_at = observed_at;
        self.expiry = expiry;
        self.last_recorded_sequence = recorded_sequence;
        self.apply_changes(changes);
    }

    fn apply_refresh(
        &mut self,
        observed_at: Timestamp,
        expiry: Expiry,
        changes: Vec<FacetChange<E>>,
    ) {
        // Resolve the final LastSeen Set before mutating stored fields so a
        // panicking ExtensionFacet::kind() leaves the entry untouched.
        let last_seen_kind = PresenceFacetKind::Builtin(ruthere_core::BuiltinFacetKind::LastSeen);
        let mut final_last_seen = None;
        for change in changes.into_iter().rev() {
            if facet_change_kind(&change) == last_seen_kind {
                if let FacetChange::Set(facet) = change {
                    final_last_seen = Some(facet);
                }
                break;
            }
        }

        self.observed_at = observed_at;
        self.expiry = expiry;
        if let Some(facet) = final_last_seen {
            self.upsert_facet(last_seen_kind, facet);
        }
    }

    fn apply_changes(&mut self, changes: Vec<FacetChange<E>>) {
        if changes.len() <= 1 {
            for change in changes {
                self.apply_single_change(change);
            }
            return;
        }

        // Collapse redundant intermediate mutations per facet kind so only the
        // effective final operation for each kind mutates stored facet order.
        let mut last_index_by_kind = HashMap::with_capacity(changes.len());
        for (index, change) in changes.iter().enumerate() {
            last_index_by_kind.insert(facet_change_kind(change), index);
        }

        for (index, change) in changes.into_iter().enumerate() {
            let kind = facet_change_kind(&change);
            if last_index_by_kind.get(&kind) == Some(&index) {
                self.apply_single_change(change);
            }
        }
    }

    fn apply_single_change(&mut self, change: FacetChange<E>) {
        match change {
            FacetChange::Set(facet) => {
                let kind = facet.kind();
                self.upsert_facet(kind, facet);
            }
            FacetChange::Clear(kind) => {
                self.remove_facet(&kind);
            }
        }
    }
}

#[derive(Clone, Debug)]
struct VisibilityTransition<S, C, R, I, V, E>
where
    E: ExtensionFacet,
{
    previous_visibility: Visibility<V>,
    materialized_snapshot: PresenceSnapshot<S, C, R, I, V, E>,
}

#[derive(Clone, Debug)]
struct RetainedChange<S, C, R, I, V, E>
where
    E: ExtensionFacet,
{
    change: StoreChange<S, C, R, I, V, E>,
    visibility_transition: Option<VisibilityTransition<S, C, R, I, V, E>>,
}

/// An in-memory store for presence updates and snapshots.
#[derive(Clone, Debug)]
pub struct InMemoryStore<S, C, R, I, V, E = Never>
where
    S: PresenceKey,
    C: PresenceKey,
    R: PresenceKey,
    I: PresenceKey,
    V: Clone + PartialEq,
    E: ExtensionFacet,
{
    next_sequence: u64,
    retained_floor_sequence: u64,
    changes: Vec<RetainedChange<S, C, R, I, V, E>>,
    entries: HashMap<PresenceEntryKey<S, C, R, I>, SnapshotState<V, E>>,
}

impl<S, C, R, I, V, E> Default for InMemoryStore<S, C, R, I, V, E>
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
            next_sequence: 0,
            retained_floor_sequence: 0,
            changes: Vec::new(),
            entries: HashMap::new(),
        }
    }
}

impl<S, C, R, I, V, E> InMemoryStore<S, C, R, I, V, E>
where
    S: PresenceKey,
    C: PresenceKey,
    R: PresenceKey,
    I: PresenceKey,
    V: Clone + PartialEq,
    E: ExtensionFacet,
{
    /// Creates an empty in-memory store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the number of stored presence entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when the store has no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the most recently assigned store sequence.
    #[must_use]
    pub const fn last_sequence(&self) -> u64 {
        self.next_sequence
    }

    /// Returns the oldest cursor position that can still be queried exactly
    /// against the retained change log.
    #[must_use]
    pub const fn retained_floor_sequence(&self) -> u64 {
        self.retained_floor_sequence
    }

    /// Compacts retained changes with `sequence <= through` and returns how
    /// many retained changes were removed.
    pub fn compact_changes_through(&mut self, through: u64) -> usize {
        let compacted_through = through.min(self.last_sequence());
        if compacted_through <= self.retained_floor_sequence {
            return 0;
        }

        let removed = self
            .changes
            .iter()
            .take_while(|entry| entry.change.sequence <= compacted_through)
            .count();
        self.changes.drain(0..removed);
        self.retained_floor_sequence = compacted_through;

        removed
    }

    /// Returns the retained-log status for `changes_since(sequence)`.
    #[must_use]
    pub fn change_status_since(&self, sequence: u64) -> RetainedStatus {
        self.retained_status_for(sequence, self.last_sequence() > sequence)
    }

    /// Returns the retained-log status for visible `changes_since(sequence)`.
    #[must_use]
    pub fn visible_change_status_since<P>(&self, sequence: u64, visibility: &P) -> RetainedStatus
    where
        P: VisibilityPolicy<S, C, R, I, V>,
    {
        self.retained_status_for(
            sequence,
            self.changes.iter().any(|entry| {
                entry.change.sequence > sequence && change_is_visible(entry, visibility)
            }),
        )
    }

    /// Returns all retained store changes with `sequence > since`, or a
    /// retained-gap error when the requested range has been compacted away.
    ///
    /// Change order matches store sequence order.
    pub fn changes_since(&self, since: u64) -> RetainedChanges<S, C, R, I, V, E> {
        self.ensure_retained_since(since)?;

        Ok(self
            .changes
            .iter()
            .filter(|entry| entry.change.sequence > since)
            .map(|entry| entry.change.clone())
            .collect())
    }

    /// Returns all retained store changes with `sequence > since` that are
    /// observable under the supplied visibility policy, or a retained-gap error
    /// when the requested range has been compacted away.
    ///
    /// Visibility transitions on existing entries are translated for each
    /// observer:
    ///
    /// - Visible to non-visible emits a redacted [`StoreChangeKind::Hidden`]
    ///   change so incremental watchers drop the entry without learning its new
    ///   visibility label or facets.
    /// - Non-visible to visible emits [`StoreChangeKind::Revealed`] carrying
    ///   the full materialized [`PresenceSnapshot`] at that sequence so
    ///   watchers can reconstruct the entry even if the widening update carried
    ///   no facet changes.
    ///
    /// Change order matches store sequence order.
    pub fn changes_since_visible<P>(
        &self,
        since: u64,
        visibility: &P,
    ) -> RetainedChanges<S, C, R, I, V, E>
    where
        P: VisibilityPolicy<S, C, R, I, V>,
    {
        self.ensure_retained_since(since)?;

        Ok(self
            .changes
            .iter()
            .filter(|entry| entry.change.sequence > since)
            .filter_map(|entry| visible_change_for(entry, visibility))
            .collect())
    }

    /// Publishes an update into the store and returns its [`PublishOutcome`].
    ///
    /// Updates for a new `(address, origin)` entry are always recorded, and
    /// that entry's initial `(address, origin)` key remains canonical for
    /// snapshots, retained changes, visibility evaluation, and removals while
    /// the entry stays live. Likewise, when an update's `visibility` compares
    /// equal to the stored `visibility` via [`PartialEq`], the stored canonical
    /// visibility value is preserved across snapshots, retained publishes, and
    /// removals. For an existing entry:
    ///
    /// - Staleness is evaluated against a single entry-level `observed_at`
    ///   watermark (updated by both recorded publishes and liveness refreshes).
    ///   If `update.observed_at` is strictly older than the stored
    ///   `observed_at`, the update is ignored and [`PublishOutcome::IgnoredStale`]
    ///   is returned—including delayed clears or facet edits older than a newer
    ///   heartbeat from the same `(address, origin)`.
    /// - If the effective final operation for every facet kind leaves
    ///   `visibility` and all non-`LastSeen` facets unchanged (and clears no
    ///   existing facet), the entry's liveness metadata is refreshed in place
    ///   and [`PublishOutcome::Refreshed`] is returned without advancing the
    ///   store sequence or appending to the retained change log.
    /// - Otherwise, the entry is updated, the store sequence advances, the
    ///   canonicalized update is appended to the retained change log, and
    ///   [`PublishOutcome::Recorded`] is returned.
    ///
    /// Removed entries (`retract` / `expire`) do not retain tombstones: a
    /// delayed publish arriving after removal is treated as a fresh entry.
    pub fn publish(&mut self, mut update: PresenceUpdate<S, C, R, I, V, E>) -> PublishOutcome {
        let key = PresenceEntryKey::new(update.address.clone(), update.origin.clone());
        match self.entries.entry(key) {
            Entry::Occupied(mut entry) => {
                if update.observed_at < entry.get().observed_at {
                    return PublishOutcome::IgnoredStale;
                }

                let semantic_changed = entry
                    .get()
                    .is_semantic_update(&update.visibility, &update.changes);
                if semantic_changed {
                    update.address = entry.key().address.clone();
                    update.origin = entry.key().origin.clone();
                    let previous_visibility = if entry.get().visibility != update.visibility {
                        Some(entry.get().visibility.clone())
                    } else {
                        update.visibility = entry.get().visibility.clone();
                        None
                    };
                    let sequence = self.next_sequence.saturating_add(1);
                    let recorded_update = update.clone();
                    let mut next_state = entry.get().clone();
                    next_state.apply_update(
                        update.visibility,
                        update.observed_at,
                        update.expiry,
                        sequence,
                        update.changes,
                    );
                    let visibility_transition = previous_visibility.map(|prev| {
                        let materialized_snapshot = materialize_snapshot(entry.key(), &next_state);
                        VisibilityTransition {
                            previous_visibility: prev,
                            materialized_snapshot,
                        }
                    });
                    let retained_change = RetainedChange {
                        change: StoreChange {
                            sequence,
                            kind: StoreChangeKind::Published(recorded_update),
                        },
                        visibility_transition,
                    };

                    *entry.get_mut() = next_state;
                    self.next_sequence = sequence;
                    self.changes.push(retained_change);
                    PublishOutcome::Recorded(sequence)
                } else {
                    entry.get_mut().apply_refresh(
                        update.observed_at,
                        update.expiry,
                        update.changes,
                    );
                    PublishOutcome::Refreshed
                }
            }
            Entry::Vacant(entry) => {
                let sequence = self.next_sequence.saturating_add(1);
                let retained_change = RetainedChange {
                    change: StoreChange {
                        sequence,
                        kind: StoreChangeKind::Published(update.clone()),
                    },
                    visibility_transition: None,
                };
                let mut state = SnapshotState::new(
                    update.visibility,
                    update.observed_at,
                    update.expiry,
                    sequence,
                );
                state.apply_changes(update.changes);

                entry.insert(state);
                self.next_sequence = sequence;
                self.changes.push(retained_change);
                PublishOutcome::Recorded(sequence)
            }
        }
    }

    /// Explicitly removes a stored entry before expiry and records a
    /// [`StoreChangeKind::Retracted`] change.
    ///
    /// Returns `Some(sequence)` when an active entry existed and was removed,
    /// or `None` when no entry was stored for `key`. Retraction frees all
    /// per-entry state immediately without retaining a tombstone.
    pub fn retract(&mut self, key: &PresenceEntryKey<S, C, R, I>) -> Option<u64> {
        let (stored_key, removed) = self.entries.remove_entry(key)?;
        self.next_sequence = self.next_sequence.saturating_add(1);
        let sequence = self.next_sequence;
        self.changes.push(RetainedChange {
            change: StoreChange {
                sequence,
                kind: StoreChangeKind::Retracted(StoreRetracted {
                    key: stored_key,
                    visibility: removed.visibility,
                }),
            },
            visibility_transition: None,
        });
        Some(sequence)
    }

    /// Returns a materialized snapshot for one stored entry.
    #[must_use]
    pub fn snapshot(
        &self,
        key: &PresenceEntryKey<S, C, R, I>,
    ) -> Option<PresenceSnapshot<S, C, R, I, V, E>> {
        self.entries
            .get_key_value(key)
            .map(|(stored_key, state)| self.materialize_snapshot(stored_key, state))
    }

    /// Returns a materialized snapshot for one stored entry when the supplied
    /// visibility policy allows it.
    #[must_use]
    pub fn snapshot_visible<P>(
        &self,
        key: &PresenceEntryKey<S, C, R, I>,
        visibility: &P,
    ) -> Option<PresenceSnapshot<S, C, R, I, V, E>>
    where
        P: VisibilityPolicy<S, C, R, I, V>,
    {
        self.entries
            .get_key_value(key)
            .and_then(|(stored_key, state)| {
                let context = VisibilityContext::new(
                    &stored_key.address,
                    &stored_key.origin,
                    &state.visibility,
                );
                if visibility.allows(&context) {
                    Some(self.materialize_snapshot(stored_key, state))
                } else {
                    None
                }
            })
    }

    /// Returns all stored snapshots for an addressed scope across origins.
    ///
    /// Snapshot order is unspecified.
    #[must_use]
    pub fn snapshots_for_address(
        &self,
        address: &PresenceAddress<S, C, R>,
    ) -> Vec<PresenceSnapshot<S, C, R, I, V, E>> {
        self.entries
            .iter()
            .filter_map(|(key, state)| {
                if &key.address == address {
                    Some(self.materialize_snapshot(key, state))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Returns all visible stored snapshots for an addressed scope across
    /// origins.
    ///
    /// Snapshot order is unspecified.
    #[must_use]
    pub fn snapshots_for_address_visible<P>(
        &self,
        address: &PresenceAddress<S, C, R>,
        visibility: &P,
    ) -> Vec<PresenceSnapshot<S, C, R, I, V, E>>
    where
        P: VisibilityPolicy<S, C, R, I, V>,
    {
        self.entries
            .iter()
            .filter_map(|(key, state)| {
                let context = VisibilityContext::new(&key.address, &key.origin, &state.visibility);
                if &key.address == address && visibility.allows(&context) {
                    Some(self.materialize_snapshot(key, state))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Returns all stored snapshots for a context across addresses and origins.
    ///
    /// Snapshot order is unspecified.
    #[must_use]
    pub fn snapshots_in_context(&self, context: &C) -> Vec<PresenceSnapshot<S, C, R, I, V, E>> {
        self.entries
            .iter()
            .filter_map(|(key, state)| {
                if &key.address.context == context {
                    Some(self.materialize_snapshot(key, state))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Returns all visible stored snapshots for a context across addresses and
    /// origins.
    ///
    /// Snapshot order is unspecified.
    #[must_use]
    pub fn snapshots_in_context_visible<P>(
        &self,
        context: &C,
        visibility: &P,
    ) -> Vec<PresenceSnapshot<S, C, R, I, V, E>>
    where
        P: VisibilityPolicy<S, C, R, I, V>,
    {
        self.entries
            .iter()
            .filter_map(|(key, state)| {
                let vis_context =
                    VisibilityContext::new(&key.address, &key.origin, &state.visibility);
                if &key.address.context == context && visibility.allows(&vis_context) {
                    Some(self.materialize_snapshot(key, state))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Returns a projected summary for one subject in a context using the
    /// default subject projection policy.
    #[must_use]
    pub fn subject_summary_in_context(
        &self,
        subject: &S,
        context: &C,
    ) -> Option<SubjectPresenceSummary<S, C, R, I, V, E>> {
        self.subject_summary_in_context_with_policy(
            subject,
            context,
            &DefaultSubjectProjectionPolicy,
        )
    }

    /// Returns a projected summary for one subject in a context using the
    /// provided subject projection policy.
    #[must_use]
    pub fn subject_summary_in_context_with_policy<P>(
        &self,
        subject: &S,
        context: &C,
        policy: &P,
    ) -> Option<SubjectPresenceSummary<S, C, R, I, V, E>>
    where
        P: SubjectProjectionPolicy<S, C, R, I, V, E>,
    {
        let snapshots = self
            .sequenced_snapshots_in_context(context)
            .into_iter()
            .filter(|entry| &entry.snapshot.address.subject == subject)
            .collect::<Vec<_>>();

        group_snapshots_by_subject(snapshots)
            .into_iter()
            .next()
            .map(|group| summarize_subject(group, policy))
    }

    /// Returns a visible projected summary for one subject in a context using
    /// the default subject projection policy.
    #[must_use]
    pub fn subject_summary_in_context_visible<P>(
        &self,
        subject: &S,
        context: &C,
        visibility: &P,
    ) -> Option<SubjectPresenceSummary<S, C, R, I, V, E>>
    where
        P: VisibilityPolicy<S, C, R, I, V>,
    {
        self.subject_summary_in_context_visible_with_policy(
            subject,
            context,
            visibility,
            &DefaultSubjectProjectionPolicy,
        )
    }

    /// Returns a visible projected summary for one subject in a context using
    /// the provided projection and visibility policies.
    #[must_use]
    pub fn subject_summary_in_context_visible_with_policy<VP, PP>(
        &self,
        subject: &S,
        context: &C,
        visibility: &VP,
        policy: &PP,
    ) -> Option<SubjectPresenceSummary<S, C, R, I, V, E>>
    where
        VP: VisibilityPolicy<S, C, R, I, V>,
        PP: SubjectProjectionPolicy<S, C, R, I, V, E>,
    {
        let snapshots = self
            .sequenced_snapshots_in_context_visible(context, visibility)
            .into_iter()
            .filter(|entry| &entry.snapshot.address.subject == subject)
            .collect::<Vec<_>>();

        group_snapshots_by_subject(snapshots)
            .into_iter()
            .next()
            .map(|group| summarize_subject(group, policy))
    }

    /// Returns projected subject summaries for all subjects in a context using
    /// the default subject projection policy.
    #[must_use]
    pub fn subject_summaries_in_context(
        &self,
        context: &C,
    ) -> Vec<SubjectPresenceSummary<S, C, R, I, V, E>> {
        self.subject_summaries_in_context_with_policy(context, &DefaultSubjectProjectionPolicy)
    }

    /// Returns projected subject summaries for all subjects in a context using
    /// the provided subject projection policy.
    #[must_use]
    pub fn subject_summaries_in_context_with_policy<P>(
        &self,
        context: &C,
        policy: &P,
    ) -> Vec<SubjectPresenceSummary<S, C, R, I, V, E>>
    where
        P: SubjectProjectionPolicy<S, C, R, I, V, E>,
    {
        group_snapshots_by_subject(self.sequenced_snapshots_in_context(context))
            .into_iter()
            .map(|group| summarize_subject(group, policy))
            .collect()
    }

    /// Returns visible projected subject summaries for all subjects in a
    /// context using the default subject projection policy.
    #[must_use]
    pub fn subject_summaries_in_context_visible<P>(
        &self,
        context: &C,
        visibility: &P,
    ) -> Vec<SubjectPresenceSummary<S, C, R, I, V, E>>
    where
        P: VisibilityPolicy<S, C, R, I, V>,
    {
        self.subject_summaries_in_context_visible_with_policy(
            context,
            visibility,
            &DefaultSubjectProjectionPolicy,
        )
    }

    /// Returns visible projected subject summaries for all subjects in a
    /// context using the provided projection and visibility policies.
    #[must_use]
    pub fn subject_summaries_in_context_visible_with_policy<VP, PP>(
        &self,
        context: &C,
        visibility: &VP,
        policy: &PP,
    ) -> Vec<SubjectPresenceSummary<S, C, R, I, V, E>>
    where
        VP: VisibilityPolicy<S, C, R, I, V>,
        PP: SubjectProjectionPolicy<S, C, R, I, V, E>,
    {
        group_snapshots_by_subject(self.sequenced_snapshots_in_context_visible(context, visibility))
            .into_iter()
            .map(|group| summarize_subject(group, policy))
            .collect()
    }

    /// Removes expired entries and returns how many were pruned.
    pub fn expire(&mut self, now: Timestamp) -> usize {
        let expired_keys = self
            .entries
            .iter()
            .filter_map(|(key, state)| {
                if state.expiry.is_expired_by(now) {
                    Some(key.clone())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();

        for key in &expired_keys {
            let removed = self
                .entries
                .remove(key)
                .expect("expired entry should still exist during removal");
            self.next_sequence = self.next_sequence.saturating_add(1);
            self.changes.push(RetainedChange {
                change: StoreChange {
                    sequence: self.next_sequence,
                    kind: StoreChangeKind::Expired(StoreExpired {
                        key: key.clone(),
                        visibility: removed.visibility,
                    }),
                },
                visibility_transition: None,
            });
        }

        expired_keys.len()
    }

    fn sequenced_snapshots_in_context(
        &self,
        context: &C,
    ) -> Vec<SequencedSnapshot<S, C, R, I, V, E>> {
        self.entries
            .iter()
            .filter_map(|(key, state)| {
                if &key.address.context == context {
                    Some(SequencedSnapshot {
                        recorded_sequence: state.last_recorded_sequence,
                        snapshot: self.materialize_snapshot(key, state),
                    })
                } else {
                    None
                }
            })
            .collect()
    }

    fn sequenced_snapshots_in_context_visible<P>(
        &self,
        context: &C,
        visibility: &P,
    ) -> Vec<SequencedSnapshot<S, C, R, I, V, E>>
    where
        P: VisibilityPolicy<S, C, R, I, V>,
    {
        self.entries
            .iter()
            .filter_map(|(key, state)| {
                let vis_context =
                    VisibilityContext::new(&key.address, &key.origin, &state.visibility);
                if &key.address.context == context && visibility.allows(&vis_context) {
                    Some(SequencedSnapshot {
                        recorded_sequence: state.last_recorded_sequence,
                        snapshot: self.materialize_snapshot(key, state),
                    })
                } else {
                    None
                }
            })
            .collect()
    }

    fn materialize_snapshot(
        &self,
        key: &PresenceEntryKey<S, C, R, I>,
        state: &SnapshotState<V, E>,
    ) -> PresenceSnapshot<S, C, R, I, V, E> {
        materialize_snapshot(key, state)
    }

    fn ensure_retained_since(&self, since: u64) -> RetainedResult<()> {
        if since < self.retained_floor_sequence {
            Err(RetainedGap::new(
                since,
                self.retained_floor_sequence,
                self.last_sequence(),
            ))
        } else {
            Ok(())
        }
    }

    fn retained_status_for(&self, sequence: u64, has_pending: bool) -> RetainedStatus {
        if sequence < self.retained_floor_sequence {
            RetainedStatus::Gap(RetainedGap::new(
                sequence,
                self.retained_floor_sequence,
                self.last_sequence(),
            ))
        } else if has_pending {
            RetainedStatus::Pending
        } else {
            RetainedStatus::UpToDate
        }
    }
}

fn facet_change_kind<E>(change: &FacetChange<E>) -> PresenceFacetKind<E::Kind>
where
    E: ExtensionFacet,
{
    match change {
        FacetChange::Set(facet) => facet.kind(),
        FacetChange::Clear(kind) => kind.clone(),
    }
}

fn materialize_snapshot<S, C, R, I, V, E>(
    key: &PresenceEntryKey<S, C, R, I>,
    state: &SnapshotState<V, E>,
) -> PresenceSnapshot<S, C, R, I, V, E>
where
    S: Clone,
    C: Clone,
    R: Clone,
    I: Clone,
    V: Clone,
    E: ExtensionFacet,
{
    PresenceSnapshot {
        address: key.address.clone(),
        origin: key.origin.clone(),
        visibility: state.visibility.clone(),
        observed_at: state.observed_at,
        expiry: state.expiry,
        facets: state
            .facets
            .iter()
            .map(|(_, facet)| facet.clone())
            .collect(),
    }
}

fn change_is_visible<S, C, R, I, V, E, P>(
    entry: &RetainedChange<S, C, R, I, V, E>,
    visibility: &P,
) -> bool
where
    E: ExtensionFacet,
    P: VisibilityPolicy<S, C, R, I, V>,
{
    match &entry.change.kind {
        StoreChangeKind::Published(update) => {
            let next_ctx =
                VisibilityContext::new(&update.address, &update.origin, &update.visibility);
            if visibility.allows(&next_ctx) {
                return true;
            }
            entry
                .visibility_transition
                .as_ref()
                .is_some_and(|transition| {
                    let prev_ctx = VisibilityContext::new(
                        &update.address,
                        &update.origin,
                        &transition.previous_visibility,
                    );
                    visibility.allows(&prev_ctx)
                })
        }
        StoreChangeKind::Expired(expired) => visibility.allows(&VisibilityContext::new(
            &expired.key.address,
            &expired.key.origin,
            &expired.visibility,
        )),
        StoreChangeKind::Retracted(retracted) => visibility.allows(&VisibilityContext::new(
            &retracted.key.address,
            &retracted.key.origin,
            &retracted.visibility,
        )),
        StoreChangeKind::Hidden(hidden) => visibility.allows(&VisibilityContext::new(
            &hidden.key.address,
            &hidden.key.origin,
            &hidden.previous_visibility,
        )),
        StoreChangeKind::Revealed(snapshot) => visibility.allows(&VisibilityContext::new(
            &snapshot.address,
            &snapshot.origin,
            &snapshot.visibility,
        )),
    }
}

fn visible_change_for<S, C, R, I, V, E, P>(
    entry: &RetainedChange<S, C, R, I, V, E>,
    visibility: &P,
) -> Option<StoreChange<S, C, R, I, V, E>>
where
    S: Clone,
    C: Clone,
    R: Clone,
    I: Clone,
    V: Clone,
    E: ExtensionFacet,
    P: VisibilityPolicy<S, C, R, I, V>,
{
    match &entry.change.kind {
        StoreChangeKind::Published(update) => {
            let next_ctx =
                VisibilityContext::new(&update.address, &update.origin, &update.visibility);
            let next_visible = visibility.allows(&next_ctx);
            if let Some(transition) = &entry.visibility_transition {
                let prev_ctx = VisibilityContext::new(
                    &update.address,
                    &update.origin,
                    &transition.previous_visibility,
                );
                let prev_visible = visibility.allows(&prev_ctx);
                match (prev_visible, next_visible) {
                    (true, true) => Some(entry.change.clone()),
                    (false, true) => Some(StoreChange {
                        sequence: entry.change.sequence,
                        kind: StoreChangeKind::Revealed(transition.materialized_snapshot.clone()),
                    }),
                    (true, false) => Some(StoreChange {
                        sequence: entry.change.sequence,
                        kind: StoreChangeKind::Hidden(StoreHidden {
                            key: PresenceEntryKey::new(
                                update.address.clone(),
                                update.origin.clone(),
                            ),
                            previous_visibility: transition.previous_visibility.clone(),
                        }),
                    }),
                    (false, false) => None,
                }
            } else {
                next_visible.then(|| entry.change.clone())
            }
        }
        StoreChangeKind::Expired(expired) => visibility
            .allows(&VisibilityContext::new(
                &expired.key.address,
                &expired.key.origin,
                &expired.visibility,
            ))
            .then(|| entry.change.clone()),
        StoreChangeKind::Retracted(retracted) => visibility
            .allows(&VisibilityContext::new(
                &retracted.key.address,
                &retracted.key.origin,
                &retracted.visibility,
            ))
            .then(|| entry.change.clone()),
        StoreChangeKind::Hidden(hidden) => visibility
            .allows(&VisibilityContext::new(
                &hidden.key.address,
                &hidden.key.origin,
                &hidden.previous_visibility,
            ))
            .then(|| entry.change.clone()),
        StoreChangeKind::Revealed(snapshot) => visibility
            .allows(&VisibilityContext::new(
                &snapshot.address,
                &snapshot.origin,
                &snapshot.visibility,
            ))
            .then(|| entry.change.clone()),
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::{
        InMemoryStore, PresenceEntryKey, PublishOutcome, RetainedStatus, StoreChangeKind,
        StoreExpired, StoreHidden, StoreRetracted, VisibilityContext, WatcherCursor,
        by_visibility_label,
    };
    use ruthere_core::{
        Activity, Availability, Expiry, ExtensionFacet, PresenceAddress, PresenceFacet,
        PresenceUpdate, Timestamp, Visibility,
    };

    #[derive(Clone, Debug, Eq, Hash, PartialEq)]
    enum DemoFacet {
        Focus(u64),
    }

    #[derive(Clone, Debug, Eq, Hash, PartialEq)]
    enum DemoFacetKind {
        Focus,
    }

    impl ExtensionFacet for DemoFacet {
        type Kind = DemoFacetKind;

        fn kind(&self) -> Self::Kind {
            match self {
                Self::Focus(..) => DemoFacetKind::Focus,
            }
        }
    }

    #[test]
    fn publish_materializes_and_clears_facets() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, &'static str>::new();
        let address = PresenceAddress::new(7_u64, 9_u64, Some(3_u64));

        let outcome = store.publish(
            PresenceUpdate::new(
                address.clone(),
                11_u64,
                Visibility::Restricted("ops"),
                Timestamp::new(20),
                Expiry::At(Timestamp::new(50)),
            )
            .set_availability(Availability::Available)
            .set_last_seen(Timestamp::new(19)),
        );

        assert_eq!(outcome, PublishOutcome::Recorded(1));

        store.publish(
            PresenceUpdate::new(
                address.clone(),
                11_u64,
                Visibility::Restricted("ops"),
                Timestamp::new(21),
                Expiry::At(Timestamp::new(55)),
            )
            .set_activity(Activity::Editing)
            .clear_last_seen(),
        );

        let snapshot = store
            .snapshot(&PresenceEntryKey::new(address.clone(), 11_u64))
            .expect("missing stored snapshot");

        assert_eq!(snapshot.availability(), Some(Availability::Available));
        assert_eq!(snapshot.activity(), Some(Activity::Editing));
        assert_eq!(snapshot.last_seen(), None);
        assert_eq!(snapshot.observed_at, Timestamp::new(21));
        assert_eq!(snapshot.expiry, Expiry::At(Timestamp::new(55)));

        let snapshot = store
            .snapshot(&PresenceEntryKey::new(address, 11_u64))
            .expect("missing stored snapshot");
        assert_eq!(snapshot.address.resource, Some(3_u64));
    }

    #[test]
    fn snapshots_for_address_return_all_origins() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, ()>::new();
        let address = PresenceAddress::new(1_u64, 2_u64, None::<u64>);

        for origin in [10_u64, 11_u64] {
            store.publish(
                PresenceUpdate::new(
                    address.clone(),
                    origin,
                    Visibility::Public,
                    Timestamp::new(origin),
                    Expiry::Never,
                )
                .set_availability(Availability::Available),
            );
        }

        let snapshots = store.snapshots_for_address(&address);

        assert_eq!(snapshots.len(), 2);
        assert!(
            snapshots
                .iter()
                .all(|snapshot| snapshot.availability() == Some(Availability::Available))
        );
    }

    #[test]
    fn snapshots_in_context_filter_to_one_context() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, ()>::new();

        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(1_u64, 100_u64, None::<u64>),
                10_u64,
                Visibility::Public,
                Timestamp::new(1),
                Expiry::Never,
            )
            .set_activity(Activity::Observing),
        );

        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(2_u64, 200_u64, None::<u64>),
                20_u64,
                Visibility::Public,
                Timestamp::new(2),
                Expiry::Never,
            )
            .set_availability(Availability::Away),
        );

        let snapshots = store.snapshots_in_context(&100_u64);

        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].address.context, 100_u64);
        assert_eq!(snapshots[0].activity(), Some(Activity::Observing));
    }

    #[test]
    fn expire_prunes_whole_entries() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, (), DemoFacet>::new();

        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(1_u64, 10_u64, None::<u64>),
                100_u64,
                Visibility::Public,
                Timestamp::new(5),
                Expiry::At(Timestamp::new(8)),
            )
            .set_extension(DemoFacet::Focus(99)),
        );

        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(2_u64, 10_u64, None::<u64>),
                101_u64,
                Visibility::Private,
                Timestamp::new(6),
                Expiry::Never,
            )
            .set_availability(Availability::Busy),
        );

        let removed = store.expire(Timestamp::new(8));
        let survivors = store.snapshots_in_context(&10_u64);
        let survivor_subjects: Vec<u64> = survivors
            .iter()
            .map(|snapshot| snapshot.address.subject)
            .collect();

        assert_eq!(removed, 1);
        assert_eq!(store.len(), 1);
        assert_eq!(survivor_subjects, Vec::from([2_u64]));
        assert!(
            survivors[0]
                .facets
                .iter()
                .all(|facet| *facet != PresenceFacet::Extension(DemoFacet::Focus(99)))
        );
    }

    #[test]
    fn subject_projection_prefers_active_resource_and_keeps_detail() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, &'static str>::new();
        let browser = PresenceAddress::new(1_u64, 42_u64, Some(10_u64));
        let mobile = PresenceAddress::new(1_u64, 42_u64, Some(11_u64));

        store.publish(
            PresenceUpdate::new(
                browser.clone(),
                100_u64,
                Visibility::Restricted("members"),
                Timestamp::new(100),
                Expiry::At(Timestamp::new(170)),
            )
            .set_availability(Availability::Available)
            .set_activity(Activity::Editing)
            .set_last_seen(Timestamp::new(110)),
        );

        store.publish(
            PresenceUpdate::new(
                mobile.clone(),
                101_u64,
                Visibility::Restricted("members"),
                Timestamp::new(105),
                Expiry::At(Timestamp::new(120)),
            )
            .set_availability(Availability::Away)
            .set_activity(Activity::Observing),
        );

        let summary = store
            .subject_summary_in_context(&1_u64, &42_u64)
            .expect("missing subject summary");

        assert_eq!(summary.subject, 1_u64);
        assert_eq!(summary.context, 42_u64);
        assert_eq!(summary.dominant_resource, Some(10_u64));
        assert_eq!(summary.dominant_origin, 100_u64);
        assert_eq!(summary.availability, Some(Availability::Available));
        assert_eq!(summary.activity, Some(Activity::Editing));
        assert_eq!(summary.last_seen, Some(Timestamp::new(110)));
        assert_eq!(summary.observed_at, Timestamp::new(105));
        assert_eq!(summary.resources.len(), 2);
    }

    #[test]
    fn subject_summaries_group_by_subject() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, ()>::new();

        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(1_u64, 5_u64, Some(10_u64)),
                100_u64,
                Visibility::Public,
                Timestamp::new(1),
                Expiry::Never,
            )
            .set_activity(Activity::Observing),
        );

        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(1_u64, 5_u64, Some(11_u64)),
                101_u64,
                Visibility::Public,
                Timestamp::new(2),
                Expiry::Never,
            )
            .set_activity(Activity::Editing),
        );

        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(2_u64, 5_u64, Some(12_u64)),
                102_u64,
                Visibility::Public,
                Timestamp::new(3),
                Expiry::Never,
            )
            .set_availability(Availability::Away),
        );

        let mut summaries = store.subject_summaries_in_context(&5_u64);
        summaries.sort_by_key(|summary| summary.subject);

        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].subject, 1_u64);
        assert_eq!(summaries[0].activity, Some(Activity::Editing));
        assert_eq!(summaries[0].resources.len(), 2);
        assert_eq!(summaries[1].subject, 2_u64);
        assert_eq!(summaries[1].availability, Some(Availability::Away));
        assert_eq!(summaries[1].resources.len(), 1);
    }

    #[test]
    fn changes_since_returns_published_updates_in_sequence_order() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, ()>::new();

        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(1_u64, 9_u64, Some(10_u64)),
                100_u64,
                Visibility::Public,
                Timestamp::new(1),
                Expiry::Never,
            )
            .set_activity(Activity::Observing),
        );
        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(1_u64, 9_u64, Some(10_u64)),
                100_u64,
                Visibility::Public,
                Timestamp::new(2),
                Expiry::Never,
            )
            .set_activity(Activity::Editing),
        );

        let changes = store.changes_since(0).expect("changes should be queryable");

        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].sequence, 1);
        assert_eq!(changes[1].sequence, 2);
        assert!(matches!(
            changes[0].kind,
            StoreChangeKind::Published(PresenceUpdate { .. })
        ));
        assert!(matches!(
            store.change_status_since(1),
            RetainedStatus::Pending
        ));
        assert!(matches!(
            store.change_status_since(2),
            RetainedStatus::UpToDate
        ));
    }

    #[test]
    fn expire_emits_expired_changes() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, ()>::new();
        let expired_key = PresenceAddress::new(1_u64, 9_u64, Some(10_u64));

        store.publish(
            PresenceUpdate::new(
                expired_key.clone(),
                100_u64,
                Visibility::Public,
                Timestamp::new(1),
                Expiry::At(Timestamp::new(5)),
            )
            .set_availability(Availability::Away),
        );
        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(2_u64, 9_u64, Some(11_u64)),
                101_u64,
                Visibility::Public,
                Timestamp::new(2),
                Expiry::Never,
            )
            .set_activity(Activity::Observing),
        );

        let removed = store.expire(Timestamp::new(5));
        let changes = store.changes_since(2).expect("changes should be queryable");

        assert_eq!(removed, 1);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].sequence, 3);
        assert!(matches!(
            &changes[0].kind,
            StoreChangeKind::Expired(StoreExpired {
                key: PresenceEntryKey { address, origin },
                visibility: Visibility::Public,
            }) if address == &expired_key && *origin == 100_u64
        ));
    }

    #[test]
    fn snapshot_visible_filters_hidden_entries() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, &'static str>::new();
        let hidden =
            PresenceEntryKey::new(PresenceAddress::new(1_u64, 9_u64, Some(10_u64)), 100_u64);
        let visible =
            PresenceEntryKey::new(PresenceAddress::new(2_u64, 9_u64, Some(11_u64)), 101_u64);
        let public_only = by_visibility_label(|visibility: &Visibility<&'static str>| {
            matches!(visibility, Visibility::Public)
        });

        store.publish(
            PresenceUpdate::new(
                hidden.address.clone(),
                hidden.origin,
                Visibility::Restricted("members"),
                Timestamp::new(1),
                Expiry::Never,
            )
            .set_activity(Activity::Editing),
        );
        store.publish(
            PresenceUpdate::new(
                visible.address.clone(),
                visible.origin,
                Visibility::Public,
                Timestamp::new(2),
                Expiry::Never,
            )
            .set_availability(Availability::Available),
        );

        assert!(store.snapshot_visible(&hidden, &public_only).is_none());
        assert!(store.snapshot_visible(&visible, &public_only).is_some());
        assert_eq!(
            store
                .snapshots_in_context_visible(&9_u64, &public_only)
                .len(),
            1
        );
    }

    #[test]
    fn subject_summaries_visible_omit_hidden_subjects() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, &'static str>::new();
        let public_only = by_visibility_label(|visibility: &Visibility<&'static str>| {
            matches!(visibility, Visibility::Public)
        });
        let member_view = by_visibility_label(|visibility: &Visibility<&'static str>| {
            matches!(
                visibility,
                Visibility::Public | Visibility::Restricted("members")
            )
        });

        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(1_u64, 5_u64, Some(10_u64)),
                100_u64,
                Visibility::Restricted("members"),
                Timestamp::new(1),
                Expiry::Never,
            )
            .set_activity(Activity::Editing),
        );
        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(2_u64, 5_u64, Some(11_u64)),
                101_u64,
                Visibility::Public,
                Timestamp::new(2),
                Expiry::Never,
            )
            .set_activity(Activity::Observing),
        );

        let public_summaries = store.subject_summaries_in_context_visible(&5_u64, &public_only);
        let member_summaries = store.subject_summaries_in_context_visible(&5_u64, &member_view);

        assert_eq!(public_summaries.len(), 1);
        assert_eq!(public_summaries[0].subject, 2_u64);
        assert_eq!(member_summaries.len(), 2);
        assert!(
            store
                .subject_summary_in_context_visible(&1_u64, &5_u64, &public_only)
                .is_none()
        );
    }

    #[test]
    fn changes_since_visible_filters_published_and_expired_changes() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, &'static str>::new();
        let public_only = by_visibility_label(|visibility: &Visibility<&'static str>| {
            matches!(visibility, Visibility::Public)
        });
        let member_view = by_visibility_label(|visibility: &Visibility<&'static str>| {
            matches!(
                visibility,
                Visibility::Public | Visibility::Restricted("members")
            )
        });

        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(1_u64, 9_u64, Some(10_u64)),
                100_u64,
                Visibility::Restricted("members"),
                Timestamp::new(1),
                Expiry::At(Timestamp::new(5)),
            )
            .set_activity(Activity::Editing),
        );
        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(2_u64, 9_u64, Some(11_u64)),
                101_u64,
                Visibility::Public,
                Timestamp::new(2),
                Expiry::Never,
            )
            .set_activity(Activity::Observing),
        );

        let member_changes = store
            .changes_since_visible(0, &member_view)
            .expect("member changes should be queryable");
        let public_changes = store
            .changes_since_visible(0, &public_only)
            .expect("public changes should be queryable");

        assert_eq!(member_changes.len(), 2);
        assert_eq!(public_changes.len(), 1);
        assert_eq!(public_changes[0].sequence, 2);
        assert!(matches!(
            store.visible_change_status_since(0, &member_view),
            RetainedStatus::Pending
        ));
        assert!(matches!(
            store.visible_change_status_since(0, &public_only),
            RetainedStatus::Pending
        ));

        let removed = store.expire(Timestamp::new(5));
        let member_expiry = store
            .changes_since_visible(2, &member_view)
            .expect("member expiry should be queryable");
        let public_expiry = store
            .changes_since_visible(2, &public_only)
            .expect("public expiry should be queryable");

        assert_eq!(removed, 1);
        assert_eq!(member_expiry.len(), 1);
        assert_eq!(public_expiry.len(), 0);
        assert!(matches!(
            &member_expiry[0].kind,
            StoreChangeKind::Expired(StoreExpired {
                visibility: Visibility::Restricted("members"),
                ..
            })
        ));
        assert!(matches!(
            store.visible_change_status_since(2, &member_view),
            RetainedStatus::Pending
        ));
        assert!(matches!(
            store.visible_change_status_since(2, &public_only),
            RetainedStatus::UpToDate
        ));
    }

    #[test]
    fn watcher_cursor_polls_changes_once() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, &'static str>::new();
        let address = PresenceAddress::new(7_u64, 9_u64, Some(3_u64));

        store.publish(
            PresenceUpdate::new(
                address.clone(),
                11_u64,
                Visibility::Public,
                Timestamp::new(20),
                Expiry::At(Timestamp::new(40)),
            )
            .set_availability(Availability::Available),
        );
        store.publish(
            PresenceUpdate::new(
                address,
                11_u64,
                Visibility::Public,
                Timestamp::new(21),
                Expiry::At(Timestamp::new(50)),
            )
            .set_activity(Activity::Editing),
        );

        let mut watcher = WatcherCursor::new();
        assert!(matches!(watcher.status(&store), RetainedStatus::Pending));

        let first_poll = watcher.poll(&store).expect("changes should be queryable");
        assert_eq!(first_poll.len(), 2);
        assert_eq!(watcher.sequence(), 2);
        assert!(matches!(watcher.status(&store), RetainedStatus::UpToDate));

        let second_poll = watcher.poll(&store).expect("changes should be queryable");
        assert!(second_poll.is_empty());
        assert_eq!(watcher.sequence(), 2);
    }

    #[test]
    fn watcher_cursor_polls_visible_changes_once() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, &'static str>::new();
        let member_visibility = by_visibility_label(|visibility: &Visibility<&'static str>| {
            matches!(
                visibility,
                Visibility::Public | Visibility::Restricted("ops")
            )
        });
        let public_visibility = by_visibility_label(|visibility: &Visibility<&'static str>| {
            matches!(visibility, Visibility::Public)
        });

        let public_address = PresenceAddress::new(7_u64, 9_u64, Some(3_u64));
        let restricted_address = PresenceAddress::new(8_u64, 9_u64, Some(4_u64));

        store.publish(
            PresenceUpdate::new(
                public_address,
                11_u64,
                Visibility::Public,
                Timestamp::new(20),
                Expiry::At(Timestamp::new(40)),
            )
            .set_availability(Availability::Available),
        );
        store.publish(
            PresenceUpdate::new(
                restricted_address,
                12_u64,
                Visibility::Restricted("ops"),
                Timestamp::new(21),
                Expiry::At(Timestamp::new(22)),
            )
            .set_activity(Activity::Editing),
        );

        let mut public_watcher = WatcherCursor::new();
        let public_first_poll = public_watcher
            .poll_visible(&store, &public_visibility)
            .expect("visible changes should be queryable");
        assert_eq!(public_first_poll.len(), 1);
        assert_eq!(public_watcher.sequence(), 2);
        assert!(matches!(
            public_watcher.status_visible(&store, &public_visibility),
            RetainedStatus::UpToDate
        ));

        store.expire(Timestamp::new(22));

        let public_second_poll = public_watcher
            .poll_visible(&store, &public_visibility)
            .expect("visible changes should be queryable");
        assert!(public_second_poll.is_empty());
        assert_eq!(public_watcher.sequence(), 3);

        let mut member_watcher = WatcherCursor::new();
        let member_first_poll = member_watcher
            .poll_visible(&store, &member_visibility)
            .expect("visible changes should be queryable");
        assert_eq!(member_first_poll.len(), 3);
        assert_eq!(member_watcher.sequence(), 3);
        assert!(matches!(
            member_watcher.status_visible(&store, &member_visibility),
            RetainedStatus::UpToDate
        ));
    }

    #[test]
    fn compaction_surfaces_gap_and_requires_baseline_rebuild() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, ()>::new();
        let activities = [Activity::Observing, Activity::Navigating, Activity::Editing];

        for (index, activity) in activities.into_iter().enumerate() {
            let observed_at = (index as u64) + 1;
            store.publish(
                PresenceUpdate::new(
                    PresenceAddress::new(1_u64, 9_u64, Some(10_u64)),
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(observed_at),
                    Expiry::Never,
                )
                .set_activity(activity),
            );
        }

        let removed = store.compact_changes_through(2);
        assert_eq!(removed, 2);
        assert_eq!(store.retained_floor_sequence(), 2);
        assert!(matches!(
            store.change_status_since(1),
            RetainedStatus::Gap(_)
        ));

        let mut watcher = WatcherCursor::from_sequence(1);
        let gap = watcher
            .poll(&store)
            .expect_err("compaction should surface a gap");
        assert_eq!(watcher.sequence(), 1);
        assert_eq!(gap.retained_floor_sequence, 2);
        assert_eq!(gap.last_sequence, 3);

        let baseline = store
            .subject_summary_in_context(&1_u64, &9_u64)
            .expect("baseline summary should still be available");
        assert_eq!(baseline.resources.len(), 1);

        watcher.reset_to(gap.last_sequence);
        let changes = watcher
            .poll(&store)
            .expect("cursor should be queryable after baseline rebuild");
        assert!(changes.is_empty());
        assert_eq!(watcher.sequence(), 3);
    }

    #[test]
    fn liveness_only_heartbeat_refreshes_without_appending_change() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, &'static str, DemoFacet>::new();
        let address = PresenceAddress::new(1_u64, 9_u64, Some(10_u64));
        let key = PresenceEntryKey::new(address.clone(), 100_u64);

        let first = store.publish(
            PresenceUpdate::new(
                address.clone(),
                100_u64,
                Visibility::Restricted("team"),
                Timestamp::new(10),
                Expiry::At(Timestamp::new(30)),
            )
            .set_availability(Availability::Available)
            .set_activity(Activity::Acting)
            .set_last_seen(Timestamp::new(10))
            .set_extension(DemoFacet::Focus(7)),
        );
        assert_eq!(first, PublishOutcome::Recorded(1));

        let heartbeat = store.publish(
            PresenceUpdate::new(
                address.clone(),
                100_u64,
                Visibility::Restricted("team"),
                Timestamp::new(20),
                Expiry::At(Timestamp::new(50)),
            )
            .set_availability(Availability::Available)
            .set_activity(Activity::Acting)
            .set_last_seen(Timestamp::new(20))
            .set_extension(DemoFacet::Focus(7)),
        );
        assert_eq!(heartbeat, PublishOutcome::Refreshed);
        assert_eq!(store.last_sequence(), 1);
        assert_eq!(
            store
                .changes_since(0)
                .expect("changes should be queryable")
                .len(),
            1
        );

        let snapshot = store.snapshot(&key).expect("entry should remain stored");
        assert_eq!(snapshot.observed_at, Timestamp::new(20));
        assert_eq!(snapshot.expiry, Expiry::At(Timestamp::new(50)));
        assert_eq!(snapshot.last_seen(), Some(Timestamp::new(20)));

        // Changing an extension facet records a new semantic change.
        let semantic = store.publish(
            PresenceUpdate::new(
                address,
                100_u64,
                Visibility::Restricted("team"),
                Timestamp::new(25),
                Expiry::At(Timestamp::new(60)),
            )
            .set_extension(DemoFacet::Focus(8)),
        );
        assert_eq!(semantic, PublishOutcome::Recorded(2));
        assert_eq!(store.last_sequence(), 2);
    }

    #[test]
    fn composed_noop_facet_changes_coalesce_as_refreshed() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, ()>::new();
        let address = PresenceAddress::new(1_u64, 9_u64, Some(10_u64));
        let key = PresenceEntryKey::new(address.clone(), 100_u64);

        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    address.clone(),
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(10),
                    Expiry::Never,
                )
                .set_activity(Activity::Editing)
                .set_last_seen(Timestamp::new(10)),
            ),
            PublishOutcome::Recorded(1)
        );

        // Intermediate overwrite back to the stored Editing state is a no-op refresh.
        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    address.clone(),
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(11),
                    Expiry::Never,
                )
                .set_activity(Activity::Idle)
                .set_activity(Activity::Editing),
            ),
            PublishOutcome::Refreshed
        );

        // Clear followed by re-setting the same value is also a no-op refresh.
        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    address.clone(),
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(12),
                    Expiry::Never,
                )
                .clear_activity()
                .set_activity(Activity::Editing),
            ),
            PublishOutcome::Refreshed
        );

        // Setting then clearing an absent facet leaves it absent -> Refreshed.
        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    address.clone(),
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(13),
                    Expiry::Never,
                )
                .set_availability(Availability::Busy)
                .clear_availability(),
            ),
            PublishOutcome::Refreshed
        );

        // Clearing then re-setting LastSeen is still liveness-only -> Refreshed.
        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    address.clone(),
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(14),
                    Expiry::Never,
                )
                .clear_last_seen()
                .set_last_seen(Timestamp::new(14)),
            ),
            PublishOutcome::Refreshed
        );
        assert_eq!(store.last_sequence(), 1);

        // Setting then clearing a present facet actually removes it -> Recorded.
        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    address.clone(),
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(15),
                    Expiry::Never,
                )
                .set_activity(Activity::Idle)
                .clear_activity(),
            ),
            PublishOutcome::Recorded(2)
        );
        assert_eq!(
            store
                .snapshot(&key)
                .expect("entry should remain stored")
                .activity(),
            None
        );

        // Setting then clearing present LastSeen removes it -> Recorded.
        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    address,
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(16),
                    Expiry::Never,
                )
                .set_last_seen(Timestamp::new(16))
                .clear_last_seen(),
            ),
            PublishOutcome::Recorded(3)
        );
        assert_eq!(
            store
                .snapshot(&key)
                .expect("entry should remain stored")
                .last_seen(),
            None
        );
    }

    #[test]
    fn coalesced_noop_with_temporary_extensions_preserves_snapshot_equality() {
        #[derive(Clone, Debug, Eq, Hash, PartialEq)]
        enum MultiFacet {
            Slot(u16, u64),
        }

        impl ExtensionFacet for MultiFacet {
            type Kind = u16;

            fn kind(&self) -> Self::Kind {
                match self {
                    Self::Slot(kind, _) => *kind,
                }
            }
        }

        let mut store = InMemoryStore::<u64, u64, u64, u64, (), MultiFacet>::new();
        let address = PresenceAddress::new(1_u64, 9_u64, Some(10_u64));
        let key = PresenceEntryKey::new(address.clone(), 100_u64);

        store.publish(
            PresenceUpdate::new(
                address.clone(),
                100_u64,
                Visibility::Public,
                Timestamp::new(10),
                Expiry::Never,
            )
            .set_availability(Availability::Available)
            .set_activity(Activity::Editing)
            .set_extension(MultiFacet::Slot(1, 10))
            .set_extension(MultiFacet::Slot(2, 20)),
        );

        let before = store.snapshot(&key).expect("initial snapshot should exist");

        // Temporarily insert and clear many extension facets while leaving final state unchanged.
        let mut noop = PresenceUpdate::new(
            address,
            100_u64,
            Visibility::Public,
            Timestamp::new(10),
            Expiry::Never,
        );
        for slot in 10_u16..40 {
            noop = noop
                .set_extension(MultiFacet::Slot(slot, u64::from(slot)))
                .clear_extension(slot);
        }

        assert_eq!(store.publish(noop), PublishOutcome::Refreshed);
        assert_eq!(store.last_sequence(), 1);
        let after = store.snapshot(&key).expect("snapshot should still exist");
        assert_eq!(before, after);
    }

    #[test]
    fn delayed_publish_after_retract_is_recorded_without_tombstones() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, ()>::new();
        let address = PresenceAddress::new(1_u64, 9_u64, Some(10_u64));
        let key = PresenceEntryKey::new(address.clone(), 100_u64);

        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    address.clone(),
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(50),
                    Expiry::Never,
                )
                .set_activity(Activity::Editing),
            ),
            PublishOutcome::Recorded(1)
        );
        assert_eq!(store.retract(&key), Some(2));
        assert!(store.is_empty());

        // Without tombstones, a delayed update arriving after retraction creates a fresh entry.
        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    address,
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(49),
                    Expiry::Never,
                )
                .set_activity(Activity::Observing),
            ),
            PublishOutcome::Recorded(3)
        );
        assert_eq!(
            store
                .snapshot(&key)
                .expect("fresh entry should be stored")
                .activity(),
            Some(Activity::Observing)
        );
    }

    #[test]
    fn delayed_clear_older_than_newer_heartbeat_is_ignored_stale() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, ()>::new();
        let address = PresenceAddress::new(1_u64, 9_u64, Some(10_u64));
        let key = PresenceEntryKey::new(address.clone(), 100_u64);

        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    address.clone(),
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(10),
                    Expiry::Never,
                )
                .set_activity(Activity::Editing),
            ),
            PublishOutcome::Recorded(1)
        );

        // Heartbeat advances the entry-level observed_at watermark to t=30.
        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    address.clone(),
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(30),
                    Expiry::Never,
                )
                .set_last_seen(Timestamp::new(30)),
            ),
            PublishOutcome::Refreshed
        );

        // A delayed clear from t=20 is rejected against the entry-level watermark.
        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    address,
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(20),
                    Expiry::Never,
                )
                .clear_activity(),
            ),
            PublishOutcome::IgnoredStale
        );
        assert_eq!(
            store
                .snapshot(&key)
                .expect("entry should remain stored")
                .activity(),
            Some(Activity::Editing)
        );
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn panicking_extension_facet_leaves_store_consistent() {
        extern crate std;

        use std::panic::{AssertUnwindSafe, catch_unwind};

        #[derive(Clone, Debug, Eq, Hash, PartialEq)]
        enum PanicFacet {
            Ok(u64),
            Boom,
        }

        impl ExtensionFacet for PanicFacet {
            type Kind = u8;

            fn kind(&self) -> Self::Kind {
                match self {
                    Self::Ok(..) => 1,
                    Self::Boom => panic!("simulated panicking extension facet"),
                }
            }
        }

        let mut store = InMemoryStore::<u64, u64, u64, u64, (), PanicFacet>::new();
        let addr_new = PresenceAddress::new(1_u64, 9_u64, Some(10_u64));
        let addr_existing = PresenceAddress::new(2_u64, 9_u64, Some(11_u64));
        let key_existing = PresenceEntryKey::new(addr_existing.clone(), 100_u64);

        // 1. Panic during initial publication leaves no entry, no sequence advance, and no retained change.
        let initial_panic = catch_unwind(AssertUnwindSafe(|| {
            store.publish(
                PresenceUpdate::new(
                    addr_new.clone(),
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(10),
                    Expiry::At(Timestamp::new(50)),
                )
                .set_extension(PanicFacet::Boom),
            );
        }));
        assert!(initial_panic.is_err());
        assert!(store.is_empty());
        assert_eq!(store.last_sequence(), 0);
        assert!(
            store
                .changes_since(0)
                .expect("changes should be queryable")
                .is_empty()
        );

        // 2. Establish a valid entry with finite expiry.
        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    addr_existing.clone(),
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(10),
                    Expiry::At(Timestamp::new(50)),
                )
                .set_activity(Activity::Editing)
                .set_extension(PanicFacet::Ok(1)),
            ),
            PublishOutcome::Recorded(1)
        );
        let before = store
            .snapshot(&key_existing)
            .expect("existing entry should be stored");
        let mut cursor = WatcherCursor::from_sequence(1);

        // 3. Panic during update after semantic change detection short-circuits
        //    (activity change plus expiry change to Never) leaves stored state,
        //    sequence, watcher status, and expiry behavior consistent.
        let update_panic = catch_unwind(AssertUnwindSafe(|| {
            store.publish(
                PresenceUpdate::new(
                    addr_existing,
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(20),
                    Expiry::Never,
                )
                .set_extension(PanicFacet::Boom)
                .set_activity(Activity::Idle),
            );
        }));
        assert!(update_panic.is_err());
        assert_eq!(store.last_sequence(), 1);
        assert!(matches!(cursor.status(&store), RetainedStatus::UpToDate));
        assert!(
            cursor
                .poll(&store)
                .expect("cursor poll should remain valid")
                .is_empty()
        );
        assert_eq!(store.snapshot(&key_existing), Some(before));

        // Original deadline at t=50 must still expire cleanly without panicking.
        assert_eq!(store.expire(Timestamp::new(50)), 1);
        assert!(store.is_empty());
    }

    #[test]
    fn stale_observation_is_ignored_without_rewinding_state() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, &'static str>::new();
        let address = PresenceAddress::new(1_u64, 9_u64, Some(10_u64));
        let key = PresenceEntryKey::new(address.clone(), 100_u64);

        let recorded = store.publish(
            PresenceUpdate::new(
                address.clone(),
                100_u64,
                Visibility::Public,
                Timestamp::new(50),
                Expiry::At(Timestamp::new(100)),
            )
            .set_activity(Activity::Editing),
        );
        assert_eq!(recorded, PublishOutcome::Recorded(1));

        let stale = store.publish(
            PresenceUpdate::new(
                address.clone(),
                100_u64,
                Visibility::Private,
                Timestamp::new(49),
                Expiry::At(Timestamp::new(60)),
            )
            .set_activity(Activity::Idle),
        );
        assert_eq!(stale, PublishOutcome::IgnoredStale);
        assert_eq!(store.last_sequence(), 1);

        let snapshot = store.snapshot(&key).expect("entry should remain stored");
        assert_eq!(snapshot.observed_at, Timestamp::new(50));
        assert_eq!(snapshot.expiry, Expiry::At(Timestamp::new(100)));
        assert_eq!(snapshot.visibility, Visibility::Public);
        assert_eq!(snapshot.activity(), Some(Activity::Editing));

        // Equal timestamp is not stale and still applies semantic changes.
        let same_time = store.publish(
            PresenceUpdate::new(
                address,
                100_u64,
                Visibility::Public,
                Timestamp::new(50),
                Expiry::At(Timestamp::new(100)),
            )
            .set_availability(Availability::Busy),
        );
        assert_eq!(same_time, PublishOutcome::Recorded(2));
    }

    #[test]
    fn retract_removes_entry_and_emits_visible_retracted_change() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, &'static str>::new();
        let address = PresenceAddress::new(1_u64, 9_u64, Some(10_u64));
        let key = PresenceEntryKey::new(address.clone(), 100_u64);
        let member_view = by_visibility_label(|visibility: &Visibility<&'static str>| {
            matches!(
                visibility,
                Visibility::Public | Visibility::Restricted("members")
            )
        });
        let public_only = by_visibility_label(|visibility: &Visibility<&'static str>| {
            matches!(visibility, Visibility::Public)
        });

        assert_eq!(store.retract(&key), None);

        store.publish(
            PresenceUpdate::new(
                address,
                100_u64,
                Visibility::Restricted("members"),
                Timestamp::new(10),
                Expiry::Never,
            )
            .set_activity(Activity::Acting),
        );

        let sequence = store.retract(&key);
        assert_eq!(sequence, Some(2));
        assert!(store.is_empty());
        assert_eq!(store.retract(&key), None);

        let member_changes = store
            .changes_since_visible(1, &member_view)
            .expect("member changes should be queryable");
        let public_changes = store
            .changes_since_visible(1, &public_only)
            .expect("public changes should be queryable");

        assert_eq!(member_changes.len(), 1);
        assert_eq!(public_changes.len(), 0);
        assert!(matches!(
            &member_changes[0].kind,
            StoreChangeKind::Retracted(StoreRetracted {
                key: retracted_key,
                visibility: Visibility::Restricted("members"),
            }) if retracted_key == &key
        ));
    }

    #[test]
    fn visibility_policy_can_enforce_origin_scoped_private_entries() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, &'static str>::new();
        let address = PresenceAddress::new(1_u64, 9_u64, Some(10_u64));
        let key = PresenceEntryKey::new(address.clone(), 100_u64);

        store.publish(
            PresenceUpdate::new(
                address,
                100_u64,
                Visibility::Private,
                Timestamp::new(10),
                Expiry::Never,
            )
            .set_activity(Activity::Acting),
        );

        let same_origin_policy =
            |ctx: &VisibilityContext<'_, u64, u64, u64, u64, &'static str>| match ctx.visibility {
                Visibility::Public => true,
                Visibility::Private => *ctx.origin == 100_u64,
                Visibility::Restricted(..) => false,
            };
        let other_origin_policy =
            |ctx: &VisibilityContext<'_, u64, u64, u64, u64, &'static str>| match ctx.visibility {
                Visibility::Public => true,
                Visibility::Private => *ctx.origin == 200_u64,
                Visibility::Restricted(..) => false,
            };

        assert!(store.snapshot_visible(&key, &same_origin_policy).is_some());
        assert!(store.snapshot_visible(&key, &other_origin_policy).is_none());
        assert_eq!(
            store
                .changes_since_visible(0, &same_origin_policy)
                .expect("changes should be queryable")
                .len(),
            1
        );
        assert_eq!(
            store
                .changes_since_visible(0, &other_origin_policy)
                .expect("changes should be queryable")
                .len(),
            0
        );
    }

    #[test]
    fn visibility_narrowing_emits_redacted_hidden_change() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, &'static str>::new();
        let address = PresenceAddress::new(1_u64, 9_u64, Some(10_u64));
        let key = PresenceEntryKey::new(address.clone(), 100_u64);
        let public_only = by_visibility_label(|visibility: &Visibility<&'static str>| {
            matches!(visibility, Visibility::Public)
        });
        let admin_only = by_visibility_label(|visibility: &Visibility<&'static str>| {
            matches!(
                visibility,
                Visibility::Public | Visibility::Restricted("admins")
            )
        });

        store.publish(
            PresenceUpdate::new(
                address.clone(),
                100_u64,
                Visibility::Public,
                Timestamp::new(10),
                Expiry::Never,
            )
            .set_activity(Activity::Observing),
        );

        let mut public_cursor = WatcherCursor::new();
        let initial = public_cursor
            .poll_visible(&store, &public_only)
            .expect("initial public poll should succeed");
        assert_eq!(initial.len(), 1);

        // Entry narrows from Public to Restricted("admins") while changing activity.
        store.publish(
            PresenceUpdate::new(
                address,
                100_u64,
                Visibility::Restricted("admins"),
                Timestamp::new(20),
                Expiry::Never,
            )
            .set_activity(Activity::Editing),
        );

        assert!(matches!(
            public_cursor.status_visible(&store, &public_only),
            RetainedStatus::Pending
        ));
        let public_delta = public_cursor
            .poll_visible(&store, &public_only)
            .expect("visibility narrowing should be observable as Hidden");
        assert_eq!(public_delta.len(), 1);
        assert_eq!(public_delta[0].sequence, 2);
        assert!(matches!(
            &public_delta[0].kind,
            StoreChangeKind::Hidden(StoreHidden {
                key: hidden_key,
                previous_visibility: Visibility::Public,
            }) if hidden_key == &key
        ));

        // Admin observer still receives the full Published update.
        let admin_delta = store
            .changes_since_visible(1, &admin_only)
            .expect("admin should see full update");
        assert_eq!(admin_delta.len(), 1);
        assert!(matches!(
            &admin_delta[0].kind,
            StoreChangeKind::Published(update)
                if update.visibility == Visibility::Restricted("admins")
        ));
    }

    #[test]
    fn visibility_reentry_emits_complete_materialized_snapshot() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, &'static str, DemoFacet>::new();
        let address = PresenceAddress::new(1_u64, 9_u64, Some(10_u64));
        let key = PresenceEntryKey::new(address.clone(), 100_u64);
        let public_only = by_visibility_label(|visibility: &Visibility<&'static str>| {
            matches!(visibility, Visibility::Public)
        });
        let owner_view = |ctx: &VisibilityContext<'_, u64, u64, u64, u64, &'static str>| {
            matches!(ctx.visibility, Visibility::Public) || *ctx.origin == 100_u64
        };

        // #1: Public with Available, Editing, and Focus(1).
        store.publish(
            PresenceUpdate::new(
                address.clone(),
                100_u64,
                Visibility::Public,
                Timestamp::new(10),
                Expiry::Never,
            )
            .set_availability(Availability::Available)
            .set_activity(Activity::Editing)
            .set_extension(DemoFacet::Focus(1)),
        );

        let mut public_cursor = WatcherCursor::new();
        let initial = public_cursor
            .poll_visible(&store, &public_only)
            .expect("initial poll should succeed");
        assert_eq!(initial.len(), 1);

        // #2: Narrow to Private -> public watcher sees Hidden.
        store.publish(PresenceUpdate::new(
            address.clone(),
            100_u64,
            Visibility::Private,
            Timestamp::new(20),
            Expiry::Never,
        ));
        let hidden = public_cursor
            .poll_visible(&store, &public_only)
            .expect("narrowing poll should succeed");
        assert_eq!(hidden.len(), 1);
        assert!(matches!(
            &hidden[0].kind,
            StoreChangeKind::Hidden(StoreHidden {
                key: hidden_key,
                previous_visibility: Visibility::Public,
            }) if hidden_key == &key
        ));

        // #3: While Private, update Activity to Acting and Focus(2).
        store.publish(
            PresenceUpdate::new(
                address.clone(),
                100_u64,
                Visibility::Private,
                Timestamp::new(30),
                Expiry::Never,
            )
            .set_activity(Activity::Acting)
            .set_extension(DemoFacet::Focus(2)),
        );
        assert!(
            public_cursor
                .poll_visible(&store, &public_only)
                .expect("private update poll should succeed")
                .is_empty()
        );

        // #4: Widen back to Public with an empty visibility-only update.
        store.publish(PresenceUpdate::new(
            address.clone(),
            100_u64,
            Visibility::Public,
            Timestamp::new(40),
            Expiry::Never,
        ));

        assert!(matches!(
            public_cursor.status_visible(&store, &public_only),
            RetainedStatus::Pending
        ));
        let revealed = public_cursor
            .poll_visible(&store, &public_only)
            .expect("widening poll should succeed");
        assert_eq!(revealed.len(), 1);
        assert_eq!(revealed[0].sequence, 4);
        match &revealed[0].kind {
            StoreChangeKind::Revealed(snapshot) => {
                assert_eq!(snapshot.address, address);
                assert_eq!(snapshot.origin, 100_u64);
                assert_eq!(snapshot.visibility, Visibility::Public);
                assert_eq!(snapshot.observed_at, Timestamp::new(40));
                assert_eq!(snapshot.availability(), Some(Availability::Available));
                assert_eq!(snapshot.activity(), Some(Activity::Acting));
                assert!(
                    snapshot
                        .facets
                        .contains(&PresenceFacet::Extension(DemoFacet::Focus(2)))
                );
            }
            other => panic!("expected Revealed snapshot on visibility re-entry, got {other:?}"),
        }

        // An observer who never lost visibility still receives the normal Published update.
        let owner_changes = store
            .changes_since_visible(3, &owner_view)
            .expect("owner changes should be queryable");
        assert_eq!(owner_changes.len(), 1);
        assert!(matches!(
            &owner_changes[0].kind,
            StoreChangeKind::Published(update) if update.changes.is_empty()
        ));

        // #5: Subsequent mutation must not retroactively alter the historical Revealed snapshot at #4.
        store.publish(
            PresenceUpdate::new(
                address,
                100_u64,
                Visibility::Public,
                Timestamp::new(50),
                Expiry::Never,
            )
            .set_activity(Activity::Idle),
        );
        let replay = store
            .changes_since_visible(3, &public_only)
            .expect("replay should succeed");
        assert_eq!(replay.len(), 2);
        assert!(matches!(
            &replay[0].kind,
            StoreChangeKind::Revealed(snapshot) if snapshot.activity() == Some(Activity::Acting)
        ));
        assert!(matches!(
            &replay[1].kind,
            StoreChangeKind::Published(update) if update.observed_at == Timestamp::new(50)
        ));
    }

    #[test]
    fn visibility_evaluation_uses_canonical_stored_key_consistently() {
        use core::hash::{Hash, Hasher};

        #[derive(Clone, Debug)]
        struct OriginWithMeta {
            id: u64,
            team: &'static str,
        }

        impl PartialEq for OriginWithMeta {
            fn eq(&self, other: &Self) -> bool {
                self.id == other.id
            }
        }

        impl Eq for OriginWithMeta {}

        impl Hash for OriginWithMeta {
            fn hash<H: Hasher>(&self, state: &mut H) {
                self.id.hash(state);
            }
        }

        let mut store = InMemoryStore::<u64, u64, u64, OriginWithMeta, ()>::new();
        let address = PresenceAddress::new(1_u64, 9_u64, Some(10_u64));
        let origin_team_a = OriginWithMeta { id: 1, team: "A" };
        let origin_team_b = OriginWithMeta { id: 1, team: "B" };
        let lookup_team_b = PresenceEntryKey::new(address.clone(), origin_team_b.clone());

        let team_a_policy = |ctx: &VisibilityContext<'_, u64, u64, u64, OriginWithMeta, ()>| {
            matches!(ctx.visibility, Visibility::Public) && ctx.origin.team == "A"
        };
        let team_b_policy = |ctx: &VisibilityContext<'_, u64, u64, u64, OriginWithMeta, ()>| {
            matches!(ctx.visibility, Visibility::Public) && ctx.origin.team == "B"
        };

        // #1: Insert Private entry with canonical origin (id: 1, team: "A").
        store.publish(
            PresenceUpdate::new(
                address.clone(),
                origin_team_a,
                Visibility::Private,
                Timestamp::new(10),
                Expiry::Never,
            )
            .set_activity(Activity::Editing),
        );

        // #2: Widen to Public using an equal-by-id origin carrying team "B".
        store.publish(PresenceUpdate::new(
            address,
            origin_team_b,
            Visibility::Public,
            Timestamp::new(20),
            Expiry::Never,
        ));

        // Team B must neither see the snapshot nor receive a Revealed snapshot its policy rejects.
        assert!(
            store
                .snapshot_visible(&lookup_team_b, &team_b_policy)
                .is_none()
        );
        let team_b_changes = store
            .changes_since_visible(0, &team_b_policy)
            .expect("team B changes should be queryable");
        assert!(team_b_changes.is_empty());

        // Team A sees the canonical snapshot, the Revealed event, and the subsequent Retracted event.
        let team_a_snapshot = store
            .snapshot_visible(&lookup_team_b, &team_a_policy)
            .expect("team A should see canonical snapshot");
        assert_eq!(team_a_snapshot.origin.team, "A");

        let team_a_changes = store
            .changes_since_visible(0, &team_a_policy)
            .expect("team A changes should be queryable");
        assert_eq!(team_a_changes.len(), 1);
        match &team_a_changes[0].kind {
            StoreChangeKind::Revealed(snapshot) => {
                assert_eq!(snapshot.origin.team, "A");
                assert!(team_a_policy(&VisibilityContext::new(
                    &snapshot.address,
                    &snapshot.origin,
                    &snapshot.visibility,
                )));
            }
            other => panic!("expected Revealed for team A, got {other:?}"),
        }

        // #3: Retract using equal key with team "B" -> still emits canonical team "A".
        assert_eq!(store.retract(&lookup_team_b), Some(3));
        let team_a_retract = store
            .changes_since_visible(2, &team_a_policy)
            .expect("team A retraction should be queryable");
        assert_eq!(team_a_retract.len(), 1);
        assert!(matches!(
            &team_a_retract[0].kind,
            StoreChangeKind::Retracted(StoreRetracted { key, .. }) if key.origin.team == "A"
        ));
        assert!(
            store
                .changes_since_visible(2, &team_b_policy)
                .expect("team B changes should be queryable")
                .is_empty()
        );
    }

    #[test]
    fn equal_visibility_labels_preserve_canonical_stored_visibility() {
        #[derive(Clone, Debug)]
        struct RoomLabel {
            room: u64,
            audience: &'static str,
        }

        impl PartialEq for RoomLabel {
            fn eq(&self, other: &Self) -> bool {
                self.room == other.room
            }
        }

        impl Eq for RoomLabel {}

        let mut store = InMemoryStore::<u64, u64, u64, u64, RoomLabel>::new();
        let address = PresenceAddress::new(1_u64, 9_u64, Some(10_u64));
        let key = PresenceEntryKey::new(address.clone(), 100_u64);

        let audience_a = by_visibility_label(
            |visibility: &Visibility<RoomLabel>| matches!(visibility, Visibility::Restricted(label) if label.audience == "A"),
        );
        let audience_b = by_visibility_label(
            |visibility: &Visibility<RoomLabel>| matches!(visibility, Visibility::Restricted(label) if label.audience == "B"),
        );

        let mut cursor_a = WatcherCursor::new();
        let mut cursor_b = WatcherCursor::new();

        // #1: Publish Editing + Available for room 1, audience A.
        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    address.clone(),
                    100_u64,
                    Visibility::Restricted(RoomLabel {
                        room: 1,
                        audience: "A",
                    }),
                    Timestamp::new(10),
                    Expiry::Never,
                )
                .set_availability(Availability::Available)
                .set_activity(Activity::Editing),
            ),
            PublishOutcome::Recorded(1)
        );
        assert_eq!(
            cursor_a
                .poll_visible(&store, &audience_a)
                .expect("audience A initial poll should succeed")
                .len(),
            1
        );
        assert!(
            cursor_b
                .poll_visible(&store, &audience_b)
                .expect("audience B initial poll should succeed")
                .is_empty()
        );

        // Equal room label with audience B and no facet changes coalesces and preserves audience A.
        assert_eq!(
            store.publish(PresenceUpdate::new(
                address.clone(),
                100_u64,
                Visibility::Restricted(RoomLabel {
                    room: 1,
                    audience: "B",
                }),
                Timestamp::new(15),
                Expiry::Never,
            )),
            PublishOutcome::Refreshed
        );
        assert!(store.snapshot_visible(&key, &audience_a).is_some());
        assert!(store.snapshot_visible(&key, &audience_b).is_none());

        // #2: Equal room label with audience B plus an activity change preserves canonical audience A
        // across stored snapshots, retained publishes, and removals.
        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    address,
                    100_u64,
                    Visibility::Restricted(RoomLabel {
                        room: 1,
                        audience: "B",
                    }),
                    Timestamp::new(20),
                    Expiry::Never,
                )
                .set_activity(Activity::Observing),
            ),
            PublishOutcome::Recorded(2)
        );

        let snap_a = store
            .snapshot_visible(&key, &audience_a)
            .expect("audience A should still see canonical snapshot");
        assert!(matches!(
            snap_a.visibility,
            Visibility::Restricted(RoomLabel {
                room: 1,
                audience: "A"
            })
        ));
        assert!(store.snapshot_visible(&key, &audience_b).is_none());

        let delta_a = cursor_a
            .poll_visible(&store, &audience_a)
            .expect("audience A should see Observing update");
        assert_eq!(delta_a.len(), 1);
        assert!(matches!(
            &delta_a[0].kind,
            StoreChangeKind::Published(update)
                if matches!(
                    update.visibility,
                    Visibility::Restricted(RoomLabel { room: 1, audience: "A" })
                )
        ));
        assert!(
            cursor_b
                .poll_visible(&store, &audience_b)
                .expect("audience B should not receive incomplete delta")
                .is_empty()
        );

        // #3: Retraction is delivered to audience A and not audience B.
        assert_eq!(store.retract(&key), Some(3));
        let retract_a = cursor_a
            .poll_visible(&store, &audience_a)
            .expect("audience A should receive retraction");
        assert_eq!(retract_a.len(), 1);
        assert!(matches!(
            &retract_a[0].kind,
            StoreChangeKind::Retracted(StoreRetracted {
                visibility: Visibility::Restricted(RoomLabel {
                    room: 1,
                    audience: "A",
                }),
                ..
            })
        ));
        assert!(
            cursor_b
                .poll_visible(&store, &audience_b)
                .expect("audience B should receive no retraction")
                .is_empty()
        );
    }

    #[test]
    fn poll_visible_advances_past_invisible_changes_to_avoid_spurious_gap() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, &'static str>::new();
        let public_only = by_visibility_label(|visibility: &Visibility<&'static str>| {
            matches!(visibility, Visibility::Public)
        });

        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(1_u64, 9_u64, Some(10_u64)),
                100_u64,
                Visibility::Public,
                Timestamp::new(1),
                Expiry::Never,
            )
            .set_activity(Activity::Observing),
        );

        let mut public_cursor = WatcherCursor::new();
        let first = public_cursor
            .poll_visible(&store, &public_only)
            .expect("initial poll should succeed");
        assert_eq!(first.len(), 1);
        assert_eq!(public_cursor.sequence(), 1);

        // Publish several non-visible restricted updates.
        for (index, activity) in [Activity::Observing, Activity::Navigating, Activity::Editing]
            .into_iter()
            .enumerate()
        {
            store.publish(
                PresenceUpdate::new(
                    PresenceAddress::new(2_u64, 9_u64, Some(11_u64)),
                    101_u64,
                    Visibility::Restricted("internal"),
                    Timestamp::new((index as u64) + 2),
                    Expiry::Never,
                )
                .set_activity(activity),
            );
        }

        // Polling advances cursor to store tail (#4) even though 0 changes were visible.
        let empty = public_cursor
            .poll_visible(&store, &public_only)
            .expect("poll over invisible changes should succeed");
        assert!(empty.is_empty());
        assert_eq!(public_cursor.sequence(), 4);

        // Compacting through #4 must not produce a spurious gap for this active cursor.
        let compacted = store.compact_changes_through(4);
        assert_eq!(compacted, 4);
        assert!(matches!(
            public_cursor.status_visible(&store, &public_only),
            RetainedStatus::UpToDate
        ));
        let after_compact = public_cursor
            .poll_visible(&store, &public_only)
            .expect("active cursor should remain valid after compaction");
        assert!(after_compact.is_empty());
    }

    #[test]
    fn custom_projection_policy_can_rank_by_extension_facets_and_origin() {
        use core::cmp::Ordering;

        use super::{DefaultSubjectProjectionPolicy, SubjectProjectionPolicy};
        use ruthere_core::PresenceSnapshot;

        #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
        enum AgentFacet {
            NeedsApproval,
        }

        #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
        enum AgentFacetKind {
            NeedsApproval,
        }

        impl ExtensionFacet for AgentFacet {
            type Kind = AgentFacetKind;

            fn kind(&self) -> Self::Kind {
                match self {
                    Self::NeedsApproval => AgentFacetKind::NeedsApproval,
                }
            }
        }

        struct SupervisorAndAttentionPolicy;

        impl
            SubjectProjectionPolicy<
                &'static str,
                &'static str,
                &'static str,
                &'static str,
                (),
                AgentFacet,
            > for SupervisorAndAttentionPolicy
        {
            fn compare_dominance(
                &self,
                left: &PresenceSnapshot<
                    &'static str,
                    &'static str,
                    &'static str,
                    &'static str,
                    (),
                    AgentFacet,
                >,
                right: &PresenceSnapshot<
                    &'static str,
                    &'static str,
                    &'static str,
                    &'static str,
                    (),
                    AgentFacet,
                >,
            ) -> Ordering {
                let left_needs_approval = left
                    .extension_facets()
                    .any(|facet| matches!(facet, AgentFacet::NeedsApproval));
                let right_needs_approval = right
                    .extension_facets()
                    .any(|facet| matches!(facet, AgentFacet::NeedsApproval));

                let left_origin_rank = u8::from(left.origin == "runtime-supervisor");
                let right_origin_rank = u8::from(right.origin == "runtime-supervisor");

                left_needs_approval
                    .cmp(&right_needs_approval)
                    .then_with(|| left_origin_rank.cmp(&right_origin_rank))
                    .then_with(|| DefaultSubjectProjectionPolicy.compare_dominance(left, right))
            }
        }

        let mut store = InMemoryStore::<
            &'static str,
            &'static str,
            &'static str,
            &'static str,
            (),
            AgentFacet,
        >::new();

        // Agent self-reports Editing on worktree-a.
        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new("agent-1", "repo-x", Some("worktree-a")),
                "agent-self",
                Visibility::Public,
                Timestamp::new(100),
                Expiry::Never,
            )
            .set_availability(Availability::Busy)
            .set_activity(Activity::Editing),
        );

        // Runtime supervisor reports the agent is Idle and NeedsApproval on terminal-1
        // without asserting availability (so fallback picks Busy from the other snapshot).
        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new("agent-1", "repo-x", Some("terminal-1")),
                "runtime-supervisor",
                Visibility::Public,
                Timestamp::new(101),
                Expiry::Never,
            )
            .set_activity(Activity::Idle)
            .set_extension(AgentFacet::NeedsApproval),
        );

        let summary = store
            .subject_summary_in_context_with_policy(
                &"agent-1",
                &"repo-x",
                &SupervisorAndAttentionPolicy,
            )
            .expect("agent summary should exist");

        assert_eq!(summary.dominant_resource, Some("terminal-1"));
        assert_eq!(summary.dominant_origin, "runtime-supervisor");
        assert_eq!(summary.activity, Some(Activity::Idle));
        assert_eq!(summary.availability, Some(Availability::Busy));
        assert_eq!(summary.resources.len(), 2);
    }

    #[test]
    fn default_projection_ranks_availability_ahead_of_recency_when_activity_ties() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, ()>::new();
        let desktop = PresenceAddress::new(1_u64, 42_u64, Some(10_u64));
        let phone = PresenceAddress::new(1_u64, 42_u64, Some(11_u64));

        // Older resource: Observing + Busy.
        store.publish(
            PresenceUpdate::new(
                desktop,
                100_u64,
                Visibility::Public,
                Timestamp::new(100),
                Expiry::Never,
            )
            .set_availability(Availability::Busy)
            .set_activity(Activity::Observing),
        );

        // Newer resource: equal activity (Observing) + weaker availability (Away).
        store.publish(
            PresenceUpdate::new(
                phone.clone(),
                101_u64,
                Visibility::Public,
                Timestamp::new(120),
                Expiry::Never,
            )
            .set_availability(Availability::Away)
            .set_activity(Activity::Observing),
        );

        // Even a subsequent liveness heartbeat on the Away resource must not flip
        // the headline from Busy to Away.
        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    phone,
                    101_u64,
                    Visibility::Public,
                    Timestamp::new(140),
                    Expiry::Never,
                )
                .set_last_seen(Timestamp::new(140)),
            ),
            PublishOutcome::Refreshed
        );

        let summary = store
            .subject_summary_in_context(&1_u64, &42_u64)
            .expect("subject summary should exist");

        assert_eq!(summary.dominant_resource, Some(10_u64));
        assert_eq!(summary.dominant_origin, 100_u64);
        assert_eq!(summary.activity, Some(Activity::Observing));
        assert_eq!(summary.availability, Some(Availability::Busy));
        assert_eq!(summary.observed_at, Timestamp::new(140));
    }

    #[test]
    fn heartbeat_does_not_flip_default_headline_on_tied_ranks() {
        let mut store = InMemoryStore::<u64, u64, u64, u64, ()>::new();
        let resource_a = PresenceAddress::new(1_u64, 42_u64, Some(10_u64));
        let resource_b = PresenceAddress::new(1_u64, 42_u64, Some(11_u64));

        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    resource_a.clone(),
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(1),
                    Expiry::Never,
                )
                .set_activity(Activity::Custom(1)),
            ),
            PublishOutcome::Recorded(1)
        );
        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    resource_b,
                    101_u64,
                    Visibility::Public,
                    Timestamp::new(2),
                    Expiry::Never,
                )
                .set_activity(Activity::Custom(2)),
            ),
            PublishOutcome::Recorded(2)
        );

        let mut cursor = WatcherCursor::new();
        let _ = cursor.poll(&store).expect("initial poll should succeed");
        assert_eq!(cursor.sequence(), 2);

        let before = store
            .subject_summary_in_context(&1_u64, &42_u64)
            .expect("summary should exist");
        assert_eq!(before.activity, Some(Activity::Custom(2)));
        assert_eq!(before.dominant_resource, Some(11_u64));
        assert_eq!(before.dominant_origin, 101_u64);

        // Heartbeat on resource A at t=3 is coalesced; watcher stays UpToDate
        // and the projected headline must remain Custom(2) / resource B.
        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    resource_a.clone(),
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(3),
                    Expiry::Never,
                )
                .set_last_seen(Timestamp::new(3)),
            ),
            PublishOutcome::Refreshed
        );
        assert!(matches!(cursor.status(&store), RetainedStatus::UpToDate));

        let after_heartbeat = store
            .subject_summary_in_context(&1_u64, &42_u64)
            .expect("summary should exist");
        assert_eq!(after_heartbeat.activity, Some(Activity::Custom(2)));
        assert_eq!(after_heartbeat.dominant_resource, Some(11_u64));
        assert_eq!(after_heartbeat.dominant_origin, 101_u64);
        assert_eq!(after_heartbeat.observed_at, Timestamp::new(3));

        // A recorded semantic transition on resource A advances its recorded
        // sequence, updates the headline, and notifies watchers.
        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    resource_a,
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(4),
                    Expiry::Never,
                )
                .set_activity(Activity::Custom(3)),
            ),
            PublishOutcome::Recorded(3)
        );
        assert!(matches!(cursor.status(&store), RetainedStatus::Pending));

        let after_recorded = store
            .subject_summary_in_context(&1_u64, &42_u64)
            .expect("summary should exist");
        assert_eq!(after_recorded.activity, Some(Activity::Custom(3)));
        assert_eq!(after_recorded.dominant_resource, Some(10_u64));
        assert_eq!(after_recorded.dominant_origin, 100_u64);
    }
}
