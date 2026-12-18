// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! In-memory runtime store for `ruthere` presence updates.
//!
//! `store` owns sequencing, reduction, and expiry for a local store.
//! It also provides local watcher cursors over the retained change log without
//! taking ownership of push delivery, watcher identity, or transport
//! integration. Per-resource, per-origin snapshots remain the canonical stored
//! truth; subject summaries are derived projections over those snapshots.

use alloc::{
    collections::{BTreeSet, VecDeque, btree_set},
    vec::Vec,
};
use core::fmt::{self, Debug};
use core::marker::PhantomData;
use hashbrown::{HashMap, HashSet, hash_map::Entry};
mod change;
mod cursor;
mod projection;
mod retained;
mod scope;
mod stats;
mod visibility;

pub use change::{StoreChange, StoreChangeKind, StoreExpired, StoreHidden, StoreRetracted};
pub use cursor::WatcherCursor;
pub use projection::{
    DefaultSubjectProjectionPolicy, SubjectPresenceSummary, SubjectProjectionPolicy,
};
use projection::{
    SequencedSnapshot, group_snapshots_by_context, group_snapshots_by_subject,
    group_snapshots_by_subject_and_context, summarize_subject,
};
pub use retained::{RetainedGap, RetainedResult, RetainedStatus};
use ruthere_core::{
    Activity, Availability, BuiltinFacet, BuiltinFacetKind, Expiry, ExtensionFacet, FacetChange,
    PresenceAddress, PresenceBeacon, PresenceFacet, PresenceFacetKind, PresenceSchema,
    PresenceSnapshot, PresenceUpdate, SchemaAddress, Timestamp, Visibility,
};
pub use scope::{SchemaWatchScope, WatchScope};
pub use stats::StoreStats;
pub use visibility::{
    LabelVisibilityPolicy, VisibilityContext, VisibilityPolicy, by_visibility_label,
};

/// Whether a liveness-only publication should be visible to watchers.
///
/// This controls future publishes. Both modes refresh the live deadline and
/// observation time without changing semantic tie-breaking in projections.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum RefreshPolicy {
    /// Update the live entry in place and leave the change log untouched.
    #[default]
    Coalesce,
    /// Append a regular published update containing only liveness metadata.
    /// Use this when replicas display ages or lease deadlines. Each accepted
    /// heartbeat costs one sequence number and one retained record, even when
    /// the clock has not advanced.
    Record,
}

/// Outcome returned by [`InMemoryStore::publish`] (and
/// [`PresenceServer::receive`](crate::PresenceServer::receive)) for one [`PresenceUpdate`].
///
/// Separating recorded transitions from liveness-only refreshes and stale
/// observations lets callers wake watchers only on [`Self::Recorded`], keep
/// heartbeat traffic from flooding the retained change log, and prevent
/// out-of-order updates from rewinding newer state.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PublishOutcome {
    /// The update was appended to the retained change log at this sequence.
    /// This includes liveness-only updates under [`RefreshPolicy::Record`].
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

/// A fully qualified key identifying one stored `(address, origin)` entry.
///
/// `InMemoryStore` stores state per addressed scope and origin so concurrent
/// publishers (such as a client and an independent supervisor) never overwrite
/// one another. Construct a key with [`Self::new`] or convert a borrowed
/// [`PresenceBeacon`], [`PresenceUpdate`], or [`PresenceSnapshot`] via [`From`].
/// Pass it to [`InMemoryStore::snapshot`], [`InMemoryStore::snapshot_visible`],
/// or [`InMemoryStore::retract`]. Entry keys are also carried on
/// [`StoreExpired::key`], [`StoreRetracted::key`], and [`StoreHidden::key`].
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

impl<Sc> From<&PresenceBeacon<Sc>>
    for PresenceEntryKey<Sc::Subject, Sc::Context, Sc::Resource, Sc::Origin>
where
    Sc: PresenceSchema,
{
    fn from(beacon: &PresenceBeacon<Sc>) -> Self {
        Self::new(beacon.address().clone(), beacon.origin().clone())
    }
}

impl<Sc> From<&PresenceSnapshot<Sc>>
    for PresenceEntryKey<Sc::Subject, Sc::Context, Sc::Resource, Sc::Origin>
where
    Sc: PresenceSchema,
{
    fn from(snapshot: &PresenceSnapshot<Sc>) -> Self {
        Self::new(snapshot.address.clone(), snapshot.origin.clone())
    }
}

impl<Sc> From<&PresenceUpdate<Sc>>
    for PresenceEntryKey<Sc::Subject, Sc::Context, Sc::Resource, Sc::Origin>
where
    Sc: PresenceSchema,
{
    fn from(update: &PresenceUpdate<Sc>) -> Self {
        Self::new(update.address.clone(), update.origin.clone())
    }
}

/// Convenience alias for the [`PresenceEntryKey`] of a [`PresenceSchema`].
pub type SchemaEntryKey<Sc> = PresenceEntryKey<
    <Sc as PresenceSchema>::Subject,
    <Sc as PresenceSchema>::Context,
    <Sc as PresenceSchema>::Resource,
    <Sc as PresenceSchema>::Origin,
>;

/// A retained-log change query over one store.
pub type RetainedChanges<Sc> = RetainedResult<Vec<StoreChange<Sc>>>;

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
    availability: Option<Availability>,
    activity: Option<Activity>,
    last_seen: Option<Timestamp>,
    /// Extension facets stored in deterministic first-insertion order; built-in
    /// facets are materialized in fixed canonical order (`Availability`,
    /// `Activity`, `LastSeen`) ahead of extensions so heartbeat history never
    /// perturbs snapshot equality across replicas.
    extensions: Vec<(E::Kind, E)>,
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
            availability: None,
            activity: None,
            last_seen: None,
            extensions: Vec::new(),
        }
    }

    fn extension(&self, kind: &E::Kind) -> Option<&E> {
        self.extensions
            .iter()
            .find_map(|(stored_kind, facet)| (stored_kind == kind).then_some(facet))
    }

    fn contains_facet(&self, kind: &PresenceFacetKind<E::Kind>) -> bool {
        match kind {
            PresenceFacetKind::Builtin(BuiltinFacetKind::Availability) => {
                self.availability.is_some()
            }
            PresenceFacetKind::Builtin(BuiltinFacetKind::Activity) => self.activity.is_some(),
            PresenceFacetKind::Builtin(BuiltinFacetKind::LastSeen) => self.last_seen.is_some(),
            PresenceFacetKind::Extension(ext_kind) => self
                .extensions
                .iter()
                .any(|(stored_kind, _)| stored_kind == ext_kind),
        }
    }

    fn upsert_extension(&mut self, kind: E::Kind, facet: E) {
        if let Some((_, existing)) = self
            .extensions
            .iter_mut()
            .find(|(stored_kind, _)| *stored_kind == kind)
        {
            *existing = facet;
        } else {
            self.extensions.push((kind, facet));
        }
    }

    fn remove_extension(&mut self, kind: &E::Kind) {
        if let Some(index) = self
            .extensions
            .iter()
            .position(|(stored_kind, _)| stored_kind == kind)
        {
            self.extensions.remove(index);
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
            FacetChange::Set(PresenceFacet::Builtin(BuiltinFacet::Availability(value))) => {
                self.availability != Some(*value)
            }
            FacetChange::Set(PresenceFacet::Builtin(BuiltinFacet::Activity(value))) => {
                self.activity != Some(*value)
            }
            FacetChange::Set(PresenceFacet::Extension(facet)) => {
                let kind = facet.kind();
                self.extension(&kind) != Some(facet)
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

    fn refresh_last_seen(changes: Vec<FacetChange<E>>) -> Option<Timestamp> {
        // Resolve the final LastSeen Set before mutating stored fields so a
        // panicking ExtensionFacet::kind() leaves the entry untouched.
        let last_seen_kind = PresenceFacetKind::Builtin(BuiltinFacetKind::LastSeen);
        let mut final_last_seen = None;
        for change in changes.into_iter().rev() {
            if facet_change_kind(&change) == last_seen_kind {
                if let FacetChange::Set(PresenceFacet::Builtin(BuiltinFacet::LastSeen(ts))) = change
                {
                    final_last_seen = Some(ts);
                }
                break;
            }
        }

        final_last_seen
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
            FacetChange::Set(PresenceFacet::Builtin(BuiltinFacet::Availability(value))) => {
                self.availability = Some(value);
            }
            FacetChange::Set(PresenceFacet::Builtin(BuiltinFacet::Activity(value))) => {
                self.activity = Some(value);
            }
            FacetChange::Set(PresenceFacet::Builtin(BuiltinFacet::LastSeen(value))) => {
                self.last_seen = Some(value);
            }
            FacetChange::Set(PresenceFacet::Extension(facet)) => {
                let kind = facet.kind();
                self.upsert_extension(kind, facet);
            }
            FacetChange::Clear(PresenceFacetKind::Builtin(BuiltinFacetKind::Availability)) => {
                self.availability = None;
            }
            FacetChange::Clear(PresenceFacetKind::Builtin(BuiltinFacetKind::Activity)) => {
                self.activity = None;
            }
            FacetChange::Clear(PresenceFacetKind::Builtin(BuiltinFacetKind::LastSeen)) => {
                self.last_seen = None;
            }
            FacetChange::Clear(PresenceFacetKind::Extension(kind)) => {
                self.remove_extension(&kind);
            }
        }
    }
}

struct VisibilityTransition<Sc>
where
    Sc: PresenceSchema,
{
    previous_visibility: Visibility<Sc::Visibility>,
    materialized_snapshot: PresenceSnapshot<Sc>,
}

impl<Sc> Clone for VisibilityTransition<Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        Self {
            previous_visibility: self.previous_visibility.clone(),
            materialized_snapshot: self.materialized_snapshot.clone(),
        }
    }
}

impl<Sc> Debug for VisibilityTransition<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VisibilityTransition")
            .field("previous_visibility", &self.previous_visibility)
            .field("materialized_snapshot", &self.materialized_snapshot)
            .finish()
    }
}

struct RetainedChange<Sc>
where
    Sc: PresenceSchema,
{
    change: StoreChange<Sc>,
    visibility_transition: Option<VisibilityTransition<Sc>>,
}

impl<Sc> Clone for RetainedChange<Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        Self {
            change: self.change.clone(),
            visibility_transition: self.visibility_transition.clone(),
        }
    }
}

impl<Sc> Debug for RetainedChange<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RetainedChange")
            .field("change", &self.change)
            .field("visibility_transition", &self.visibility_transition)
            .finish()
    }
}

struct StoredEntry<Sc>
where
    Sc: PresenceSchema,
{
    key: SchemaEntryKey<Sc>,
    state: SnapshotState<Sc::Visibility, Sc::Extension>,
    schema: PhantomData<fn() -> Sc>,
}

impl<Sc> Clone for StoredEntry<Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        Self {
            key: self.key.clone(),
            state: self.state.clone(),
            schema: PhantomData,
        }
    }
}

impl<Sc> Debug for StoredEntry<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredEntry")
            .field("key", &self.key)
            .field("state", &self.state)
            .finish()
    }
}

/// Zero-allocation borrowed read view over a single live entry stored in an
/// [`InMemoryStore`].
///
/// Returned by [`InMemoryStore::entry`], [`InMemoryStore::entry_visible`],
/// [`InMemoryStore::entries_in_scope`], [`InMemoryStore::entries_in_scope_visible`],
/// [`InMemoryStore::entries_for_origin`],
/// [`InMemoryStore::entries_for_origin_visible`], and
/// [`InMemoryStore::entries_for_address`].
///
/// Use `EntryView` to inspect keys, liveness metadata, visibility, built-in
/// facets, and extension facets without allocating or cloning a full
/// [`PresenceSnapshot`]. Call [`Self::to_snapshot`] only for entries you
/// actually need to materialize as owned snapshots.
pub struct EntryView<'a, Sc>
where
    Sc: PresenceSchema,
{
    entry: &'a StoredEntry<Sc>,
}

impl<Sc> Clone for EntryView<'_, Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        *self
    }
}

impl<Sc> Copy for EntryView<'_, Sc> where Sc: PresenceSchema {}

impl<Sc> Debug for EntryView<'_, Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EntryView")
            .field("key", &self.entry.key)
            .field("visibility", &self.entry.state.visibility)
            .field("observed_at", &self.entry.state.observed_at)
            .field("expiry", &self.entry.state.expiry)
            .field("availability", &self.entry.state.availability)
            .field("activity", &self.entry.state.activity)
            .field("last_seen", &self.entry.state.last_seen)
            .field("extension_count", &self.entry.state.extensions.len())
            .finish()
    }
}

impl<'a, Sc> EntryView<'a, Sc>
where
    Sc: PresenceSchema,
{
    const fn new(entry: &'a StoredEntry<Sc>) -> Self {
        Self { entry }
    }

    /// Returns the canonical stored `(address, origin)` key.
    #[must_use]
    pub const fn key(&self) -> &'a SchemaEntryKey<Sc> {
        &self.entry.key
    }

    /// Returns the canonical stored presence address.
    #[must_use]
    pub const fn address(&self) -> &'a SchemaAddress<Sc> {
        &self.entry.key.address
    }

    /// Returns the canonical asserting origin.
    #[must_use]
    pub const fn origin(&self) -> &'a Sc::Origin {
        &self.entry.key.origin
    }

    /// Returns the canonical stored visibility label.
    #[must_use]
    pub const fn visibility(&self) -> &'a Visibility<Sc::Visibility> {
        &self.entry.state.visibility
    }

    /// Returns the entry's latest observation timestamp.
    #[must_use]
    pub const fn observed_at(&self) -> Timestamp {
        self.entry.state.observed_at
    }

    /// Returns the entry's expiry deadline.
    #[must_use]
    pub const fn expiry(&self) -> Expiry {
        self.entry.state.expiry
    }

    /// Returns `true` when this entry's expiry deadline has elapsed by `now`.
    #[must_use]
    pub const fn is_expired_by(&self, now: Timestamp) -> bool {
        self.entry.state.expiry.is_expired_by(now)
    }

    /// Returns the built-in [`Availability`] facet, if present.
    #[must_use]
    pub const fn availability(&self) -> Option<Availability> {
        self.entry.state.availability
    }

    /// Returns the built-in [`Activity`] facet, if present.
    #[must_use]
    pub const fn activity(&self) -> Option<Activity> {
        self.entry.state.activity
    }

    /// Returns the built-in `LastSeen` timestamp facet, if present.
    #[must_use]
    pub const fn last_seen(&self) -> Option<Timestamp> {
        self.entry.state.last_seen
    }

    /// Returns the application-defined extension facet matching `kind`, if
    /// present, without allocating or cloning.
    #[must_use]
    pub fn extension_facet(
        &self,
        kind: &<Sc::Extension as ExtensionFacet>::Kind,
    ) -> Option<&'a Sc::Extension> {
        self.entry
            .state
            .extensions
            .iter()
            .find_map(|(stored_kind, facet)| (stored_kind == kind).then_some(facet))
    }

    /// Returns a zero-allocation iterator over all stored extension facets in
    /// deterministic first-insertion order.
    ///
    /// The returned iterator borrows only the underlying store (`'a`) and not
    /// `&self`.
    pub fn extension_facets(&self) -> impl Iterator<Item = &'a Sc::Extension> + use<'a, Sc> {
        self.entry.state.extensions.iter().map(|(_, facet)| facet)
    }

    /// Returns the total number of materialized facets (built-ins plus
    /// extensions) currently stored on this entry (`O(1)`).
    #[must_use]
    pub fn facet_count(&self) -> usize {
        usize::from(self.entry.state.availability.is_some())
            + usize::from(self.entry.state.activity.is_some())
            + usize::from(self.entry.state.last_seen.is_some())
            + self.entry.state.extensions.len()
    }

    /// Materializes an owned [`PresenceSnapshot`] for this entry.
    #[must_use]
    pub fn to_snapshot(&self) -> PresenceSnapshot<Sc> {
        materialize_snapshot(&self.entry.key, &self.entry.state)
    }
}

enum EntryIdIter<'a> {
    Empty,
    Set(btree_set::Iter<'a, u64>),
    Intersection {
        smaller: btree_set::Iter<'a, u64>,
        larger: &'a BTreeSet<u64>,
    },
}

impl Iterator for EntryIdIter<'_> {
    type Item = u64;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::Set(iter) => iter.next().copied(),
            Self::Intersection { smaller, larger } => {
                for &id in smaller.by_ref() {
                    if larger.contains(&id) {
                        return Some(id);
                    }
                }
                None
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct StoreCounters {
    recorded_publishes: u64,
    refreshed_publishes: u64,
    ignored_stale_publishes: u64,
    retracted_entries: u64,
    expired_entries: u64,
    compacted_changes: u64,
}

/// An in-memory presence store owning reduction, sequencing, secondary
/// indices, expiry execution, visibility-filtered reads, subject projections,
/// and a retained change log.
///
/// Use `InMemoryStore` directly when you own presence state in-process, or
/// wrap it in [`PresenceServer`](crate::PresenceServer) when you want the narrower
/// [`PresenceIngress`](crate::PresenceIngress) / [`PresenceWatch`](crate::PresenceWatch) server seam.
///
/// # Method Groups
///
/// - **Writes & lifecycle:** [`Self::publish`], [`Self::retract`],
///   [`Self::retract_scope`], [`Self::retract_origin`], [`Self::retract_where`],
///   [`Self::next_expiry`], [`Self::expire`],
///   [`Self::compact_changes_through`], [`Self::compact_to_latest`], and
///   [`Self::discard_changes`].
/// - **Zero-allocation borrowed views:** [`Self::entry`],
///   [`Self::entry_visible`], [`Self::entries_in_scope`],
///   [`Self::entries_in_scope_visible`], [`Self::entries_for_origin`],
///   [`Self::entries_for_origin_visible`], and [`Self::entries_for_address`].
/// - **Raw canonical snapshots:** [`Self::snapshot`],
///   [`Self::snapshots_for_address`], [`Self::snapshots_in_context`],
///   [`Self::snapshots_for_subject`], [`Self::snapshots_for_origin`],
///   [`Self::snapshots_in_scope`], plus `*_visible` variants accepting a
///   [`VisibilityPolicy`].
/// - **Derived subject projections:** [`Self::subject_summary_in_context`],
///   [`Self::subject_summaries_in_context`],
///   [`Self::subject_summaries_for_subject`],
///   [`Self::subject_summaries_in_scope`], plus `*_visible` and
///   `*_with_policy` variants.
/// - **Retained change log:** [`Self::iter_changes_since`], [`Self::changes_since`],
///   [`Self::changes_since_visible_scoped`],
///   [`Self::changes_since_visible_scoped_bounded`], and status probes (usually
///   driven via [`WatcherCursor`]).
/// - **Diagnostics:** [`Self::stats`], [`Self::len`], [`Self::len_in_scope`],
///   [`Self::len_for_origin`], [`Self::contains_key`], [`Self::last_sequence`],
///   and [`Self::retained_floor_sequence`].
///
/// Entries are indexed internally by key, context, subject, address, origin,
/// and expiry deadline so common lookups, origin disconnect teardowns, and
/// expiry passes avoid full-store scans while keeping read and expiry order
/// deterministic. Empty index buckets are pruned when entries are removed.
pub struct InMemoryStore<Sc>
where
    Sc: PresenceSchema,
{
    refresh_policy: RefreshPolicy,
    next_sequence: u64,
    next_entry_id: u64,
    retained_floor_sequence: u64,
    changes: VecDeque<RetainedChange<Sc>>,
    entries: HashMap<u64, StoredEntry<Sc>>,
    live_ids: BTreeSet<u64>,
    key_to_id: HashMap<SchemaEntryKey<Sc>, u64>,
    by_context: HashMap<Sc::Context, BTreeSet<u64>>,
    by_subject: HashMap<Sc::Subject, BTreeSet<u64>>,
    by_address: HashMap<SchemaAddress<Sc>, BTreeSet<u64>>,
    by_origin: HashMap<Sc::Origin, BTreeSet<u64>>,
    by_expiry: BTreeSet<(Timestamp, u64)>,
    counters: StoreCounters,
}

impl<Sc> Clone for InMemoryStore<Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        Self {
            refresh_policy: self.refresh_policy,
            next_sequence: self.next_sequence,
            next_entry_id: self.next_entry_id,
            retained_floor_sequence: self.retained_floor_sequence,
            changes: self.changes.clone(),
            entries: self.entries.clone(),
            live_ids: self.live_ids.clone(),
            key_to_id: self.key_to_id.clone(),
            by_context: self.by_context.clone(),
            by_subject: self.by_subject.clone(),
            by_address: self.by_address.clone(),
            by_origin: self.by_origin.clone(),
            by_expiry: self.by_expiry.clone(),
            counters: self.counters,
        }
    }
}

impl<Sc> Debug for InMemoryStore<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InMemoryStore")
            .field("refresh_policy", &self.refresh_policy)
            .field("next_sequence", &self.next_sequence)
            .field("next_entry_id", &self.next_entry_id)
            .field("retained_floor_sequence", &self.retained_floor_sequence)
            .field("changes", &self.changes)
            .field("entries", &self.entries)
            .field("live_ids", &self.live_ids)
            .field("key_to_id", &self.key_to_id)
            .field("by_context", &self.by_context)
            .field("by_subject", &self.by_subject)
            .field("by_address", &self.by_address)
            .field("by_origin", &self.by_origin)
            .field("by_expiry", &self.by_expiry)
            .field("counters", &self.counters)
            .finish()
    }
}

impl<Sc> Default for InMemoryStore<Sc>
where
    Sc: PresenceSchema,
{
    fn default() -> Self {
        Self {
            refresh_policy: RefreshPolicy::default(),
            next_sequence: 0,
            next_entry_id: 0,
            retained_floor_sequence: 0,
            changes: VecDeque::new(),
            entries: HashMap::new(),
            live_ids: BTreeSet::new(),
            key_to_id: HashMap::new(),
            by_context: HashMap::new(),
            by_subject: HashMap::new(),
            by_address: HashMap::new(),
            by_origin: HashMap::new(),
            by_expiry: BTreeSet::new(),
            counters: StoreCounters::default(),
        }
    }
}

impl<Sc> InMemoryStore<Sc>
where
    Sc: PresenceSchema,
{
    /// Creates an empty in-memory store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures how future liveness-only updates reach watchers.
    /// Defaults to [`RefreshPolicy::Coalesce`]. Existing history is unchanged.
    #[must_use]
    pub fn with_refresh_policy(mut self, policy: RefreshPolicy) -> Self {
        self.refresh_policy = policy;
        self
    }

    /// Returns the active policy for liveness-only updates.
    /// See [`Self::with_refresh_policy`] to change it.
    #[must_use]
    pub const fn refresh_policy(&self) -> RefreshPolicy {
        self.refresh_policy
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

    /// Returns `true` when an entry is currently stored for `key` (`O(1)`).
    ///
    /// Prefer this over [`Self::snapshot`] when checking membership or
    /// computing capacity deltas without cloning materialized facets.
    #[must_use]
    pub fn contains_key(&self, key: &SchemaEntryKey<Sc>) -> bool {
        self.key_to_id.contains_key(key)
    }

    /// Returns the number of stored entries matching `scope` without cloning
    /// snapshots or facets.
    ///
    /// Runs in `O(1)` expected time for [`WatchScope::All`],
    /// [`WatchScope::Context`], and [`WatchScope::Subject`], and
    /// `O(min(|subject|, |context|) * log(max(|subject|, |context|)))` for
    /// [`WatchScope::SubjectInContext`].
    #[must_use]
    pub fn len_in_scope(&self, scope: &SchemaWatchScope<Sc>) -> usize {
        match scope {
            WatchScope::All => self.entries.len(),
            WatchScope::Context(context) => self.by_context.get(context).map_or(0, BTreeSet::len),
            WatchScope::Subject(subject) => self.by_subject.get(subject).map_or(0, BTreeSet::len),
            WatchScope::SubjectInContext { subject, context } => {
                let (Some(subject_ids), Some(context_ids)) =
                    (self.by_subject.get(subject), self.by_context.get(context))
                else {
                    return 0;
                };
                let (smaller, larger) = if subject_ids.len() <= context_ids.len() {
                    (subject_ids, context_ids)
                } else {
                    (context_ids, subject_ids)
                };
                smaller.iter().filter(|id| larger.contains(*id)).count()
            }
        }
    }

    /// Returns the number of stored entries asserted by `origin` (`O(1)`).
    #[must_use]
    pub fn len_for_origin(&self, origin: &Sc::Origin) -> usize {
        self.by_origin.get(origin).map_or(0, BTreeSet::len)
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

    /// Returns the earliest finite expiry deadline among currently stored
    /// entries, if any.
    ///
    /// Event loops and schedulers can use this to schedule the next
    /// [`Self::expire`] pass without polling blindly.
    #[must_use]
    pub fn next_expiry(&self) -> Option<Timestamp> {
        self.by_expiry.first().map(|(deadline, _)| *deadline)
    }

    /// Returns point-in-time diagnostic gauges and cumulative lifecycle
    /// counters for this store.
    #[must_use]
    pub fn stats(&self) -> StoreStats {
        StoreStats {
            active_entries: self.entries.len(),
            active_contexts: self.by_context.len(),
            active_subjects: self.by_subject.len(),
            expiring_entries: self.by_expiry.len(),
            retained_changes: self.changes.len(),
            retained_floor_sequence: self.retained_floor_sequence,
            last_sequence: self.next_sequence,
            recorded_publishes: self.counters.recorded_publishes,
            refreshed_publishes: self.counters.refreshed_publishes,
            ignored_stale_publishes: self.counters.ignored_stale_publishes,
            retracted_entries: self.counters.retracted_entries,
            expired_entries: self.counters.expired_entries,
            compacted_changes: self.counters.compacted_changes,
        }
    }

    /// Compacts retained changes with `sequence <= through` and returns how
    /// many retained changes were removed.
    ///
    /// Compaction prunes only historical [`StoreChange`] records—it never
    /// deletes active snapshots. After compaction, [`Self::retained_floor_sequence`]
    /// advances to `through.min(self.last_sequence())`, and any [`WatcherCursor`]
    /// positioned strictly below that floor will receive [`RetainedGap`] and
    /// must rebuild from [`Self::snapshots_in_scope_visible`].
    pub fn compact_changes_through(&mut self, through: u64) -> usize {
        let compacted_through = through.min(self.last_sequence());
        if compacted_through <= self.retained_floor_sequence {
            return 0;
        }

        let removed = self
            .changes
            .partition_point(|entry| entry.change.sequence <= compacted_through);
        self.changes.drain(0..removed);
        self.retained_floor_sequence = compacted_through;
        self.counters.compacted_changes = self
            .counters
            .compacted_changes
            .saturating_add(removed as u64);

        removed
    }

    /// Keeps at most the latest `keep` changes and returns the number removed.
    ///
    /// Call after processing the current batch. This trims history once without
    /// changing live entries or setting a limit on subsequent writes. Cursors
    /// below the new floor receive [`RetainedGap`]. A zero window is equivalent
    /// to [`Self::discard_changes`].
    pub fn compact_to_latest(&mut self, keep: u64) -> usize {
        self.compact_changes_through(self.last_sequence().saturating_sub(keep))
    }

    /// Discards all currently retained changes and returns the number removed.
    ///
    /// Snapshot-only consumers can call this after each batch. Live entries and
    /// sequence numbers are preserved. The retained floor advances to the tail.
    pub fn discard_changes(&mut self) -> usize {
        self.compact_changes_through(self.last_sequence())
    }

    /// Returns the retained-log status for `changes_since(sequence)`.
    #[must_use]
    pub fn change_status_since(&self, sequence: u64) -> RetainedStatus {
        self.retained_status_for(sequence, self.last_sequence() > sequence)
    }

    /// Returns the retained-log status for changes matching `scope` with
    /// `sequence > since`.
    #[must_use]
    pub fn change_status_since_scoped(
        &self,
        sequence: u64,
        scope: &SchemaWatchScope<Sc>,
    ) -> RetainedStatus {
        if sequence < self.retained_floor_sequence || sequence > self.last_sequence() {
            return self.retained_status_for(sequence, false);
        }
        let start = self.first_change_index_after(sequence);
        let has_pending = self
            .changes
            .range(start..)
            .any(|entry| scope.matches(entry.change.address()));
        self.retained_status_for(sequence, has_pending)
    }

    /// Returns the retained-log status for visible `changes_since(sequence)`.
    #[must_use]
    pub fn visible_change_status_since<P>(&self, sequence: u64, visibility: &P) -> RetainedStatus
    where
        P: VisibilityPolicy<Sc>,
    {
        self.visible_change_status_since_scoped(sequence, &WatchScope::All, visibility)
    }

    /// Returns the retained-log status for visible changes matching `scope`
    /// with `sequence > since`.
    #[must_use]
    pub fn visible_change_status_since_scoped<P>(
        &self,
        sequence: u64,
        scope: &SchemaWatchScope<Sc>,
        visibility: &P,
    ) -> RetainedStatus
    where
        P: VisibilityPolicy<Sc>,
    {
        if sequence < self.retained_floor_sequence || sequence > self.last_sequence() {
            return self.retained_status_for(sequence, false);
        }
        let start = self.first_change_index_after(sequence);
        let has_pending = self.changes.range(start..).any(|entry| {
            scope.matches(entry.change.address()) && change_is_visible(entry, visibility)
        });
        self.retained_status_for(sequence, has_pending)
    }

    /// Borrows unfiltered changes strictly after `since`, in sequence order,
    /// without allocating or cloning payloads. Returns [`RetainedGap`] before
    /// iteration if `since` is below the retained floor or ahead of the tail.
    ///
    /// Use this for trusted local processing. Use [`Self::changes_since_visible`]
    /// for observer delivery so visibility transitions are redacted correctly.
    pub fn iter_changes_since(
        &self,
        since: u64,
    ) -> RetainedResult<impl ExactSizeIterator<Item = &StoreChange<Sc>> + DoubleEndedIterator> {
        self.ensure_retained_since(since)?;
        let start = self.first_change_index_after(since);
        Ok(self.changes.range(start..).map(|entry| &entry.change))
    }

    /// Returns all retained store changes with `sequence > since`, or a
    /// retained-gap error when the requested range has been compacted away.
    ///
    /// Change order matches store sequence order.
    pub fn changes_since(&self, since: u64) -> RetainedChanges<Sc> {
        Ok(self.iter_changes_since(since)?.cloned().collect())
    }

    /// Returns all retained store changes matching `scope` with
    /// `sequence > since`, or a retained-gap error when the requested range has
    /// been compacted away.
    ///
    /// Change order matches store sequence order.
    pub fn changes_since_scoped(
        &self,
        since: u64,
        scope: &SchemaWatchScope<Sc>,
    ) -> RetainedChanges<Sc> {
        Ok(self
            .iter_changes_since(since)?
            .filter(|change| scope.matches(change.address()))
            .cloned()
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
    pub fn changes_since_visible<P>(&self, since: u64, visibility: &P) -> RetainedChanges<Sc>
    where
        P: VisibilityPolicy<Sc>,
    {
        self.changes_since_visible_scoped(since, &WatchScope::All, visibility)
    }

    /// Returns all retained store changes matching `scope` with
    /// `sequence > since` that are observable under the supplied visibility
    /// policy, or a retained-gap error when the requested range has been
    /// compacted away.
    ///
    /// Change order matches store sequence order.
    pub fn changes_since_visible_scoped<P>(
        &self,
        since: u64,
        scope: &SchemaWatchScope<Sc>,
        visibility: &P,
    ) -> RetainedChanges<Sc>
    where
        P: VisibilityPolicy<Sc>,
    {
        self.ensure_retained_since(since)?;
        let start = self.first_change_index_after(since);

        Ok(self
            .changes
            .range(start..)
            .filter(|entry| scope.matches(entry.change.address()))
            .filter_map(|entry| visible_change_for(entry, visibility))
            .collect())
    }

    /// Returns up to `max_changes` visible retained store changes matching
    /// `scope` with `sequence > since`, paired with the highest store sequence
    /// scanned.
    ///
    /// Traversal stops immediately once `max_changes` visible changes have
    /// been collected, keeping multi-chunk catch-up work linear in the number
    /// of retained entries rather than quadratic. When fewer than
    /// `max_changes` visible changes remain, the returned sequence advances to
    /// [`Self::last_sequence`], skipping trailing out-of-scope or non-visible
    /// changes.
    ///
    /// When `max_changes == 0`, no changes are materialized: the returned
    /// sequence stays at `since` if at least one matching visible change
    /// exists, or advances to [`Self::last_sequence`] if all pending changes
    /// are excluded.
    pub fn changes_since_visible_scoped_bounded<P>(
        &self,
        since: u64,
        scope: &SchemaWatchScope<Sc>,
        visibility: &P,
        max_changes: usize,
    ) -> RetainedResult<(Vec<StoreChange<Sc>>, u64)>
    where
        P: VisibilityPolicy<Sc>,
    {
        self.ensure_retained_since(since)?;
        let start = self.first_change_index_after(since);

        if max_changes == 0 {
            for entry in self.changes.range(start..) {
                if scope.matches(entry.change.address())
                    && visible_change_for(entry, visibility).is_some()
                {
                    return Ok((Vec::new(), since));
                }
            }
            return Ok((Vec::new(), since.max(self.last_sequence())));
        }

        let mut collected = Vec::new();
        for entry in self.changes.range(start..) {
            if !scope.matches(entry.change.address()) {
                continue;
            }
            if let Some(change) = visible_change_for(entry, visibility) {
                let seq = change.sequence;
                collected.push(change);
                if collected.len() == max_changes {
                    return Ok((collected, seq));
                }
            }
        }

        Ok((collected, since.max(self.last_sequence())))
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
    ///   and by default [`PublishOutcome::Refreshed`] leaves the log unchanged.
    ///   With [`RefreshPolicy::Record`], [`PublishOutcome::Recorded`] supplies a
    ///   sequence for the refresh without changing semantic recency.
    /// - Otherwise, the entry is updated, the store sequence advances, the
    ///   canonicalized update is appended to the retained change log, and
    ///   [`PublishOutcome::Recorded`] is returned.
    ///
    /// Removed entries (`retract` / `expire`) do not retain tombstones: a
    /// delayed publish arriving after removal is treated as a fresh entry.
    pub fn publish(&mut self, mut update: PresenceUpdate<Sc>) -> PublishOutcome {
        let key = PresenceEntryKey::new(update.address.clone(), update.origin.clone());
        if let Some(&entry_id) = self.key_to_id.get(&key) {
            let (is_stale, semantic_changed, previous_visibility, old_expiry) = {
                let stored = self
                    .entries
                    .get(&entry_id)
                    .expect("indexed entry id should exist in entries");
                let state = &stored.state;
                if update.observed_at < state.observed_at {
                    (true, false, None, state.expiry)
                } else {
                    let semantic = state.is_semantic_update(&update.visibility, &update.changes);
                    let prev_vis = if semantic && state.visibility != update.visibility {
                        Some(state.visibility.clone())
                    } else {
                        if semantic {
                            update.visibility = state.visibility.clone();
                        }
                        None
                    };
                    (false, semantic, prev_vis, state.expiry)
                }
            };

            if is_stale {
                self.counters.ignored_stale_publishes =
                    self.counters.ignored_stale_publishes.saturating_add(1);
                return PublishOutcome::IgnoredStale;
            }

            let new_expiry = update.expiry;

            if semantic_changed {
                let stored = self
                    .entries
                    .get(&entry_id)
                    .expect("indexed entry id should exist in entries");
                update.address = stored.key.address.clone();
                update.origin = stored.key.origin.clone();
                let sequence = self.next_sequence.saturating_add(1);
                let recorded_update = update.clone();
                let mut next_state = stored.state.clone();
                next_state.apply_update(
                    update.visibility,
                    update.observed_at,
                    update.expiry,
                    sequence,
                    update.changes,
                );
                let visibility_transition = previous_visibility.map(|prev| VisibilityTransition {
                    previous_visibility: prev,
                    materialized_snapshot: materialize_snapshot(&stored.key, &next_state),
                });
                let retained_change = RetainedChange {
                    change: StoreChange {
                        sequence,
                        kind: StoreChangeKind::Published(recorded_update),
                    },
                    visibility_transition,
                };

                self.entries
                    .get_mut(&entry_id)
                    .expect("indexed entry id should exist in entries")
                    .state = next_state;
                self.update_expiry_index(entry_id, old_expiry, new_expiry);
                self.next_sequence = sequence;
                self.changes.push_back(retained_change);
                self.counters.recorded_publishes =
                    self.counters.recorded_publishes.saturating_add(1);
                PublishOutcome::Recorded(sequence)
            } else {
                let last_seen = SnapshotState::<Sc::Visibility, Sc::Extension>::refresh_last_seen(
                    update.changes,
                );
                let stored = self
                    .entries
                    .get_mut(&entry_id)
                    .expect("indexed entry id should exist");
                // Equal incoming keys, visibility labels and extension values can
                // carry different representations. Keep the canonical originals
                // and transmit only the liveness fields actually applied.
                let refresh = (self.refresh_policy == RefreshPolicy::Record).then(|| {
                    let update = PresenceUpdate::<Sc>::new(
                        stored.key.address.clone(),
                        stored.key.origin.clone(),
                        stored.state.visibility.clone(),
                        update.observed_at,
                        new_expiry,
                    );
                    if let Some(ts) = last_seen {
                        update.set_last_seen(ts)
                    } else {
                        update
                    }
                });
                stored.state.observed_at = update.observed_at;
                stored.state.expiry = new_expiry;
                if let Some(ts) = last_seen {
                    stored.state.last_seen = Some(ts);
                }
                self.update_expiry_index(entry_id, old_expiry, new_expiry);
                if let Some(refresh) = refresh {
                    let sequence = self.next_sequence.saturating_add(1);
                    self.next_sequence = sequence;
                    self.changes.push_back(RetainedChange {
                        change: StoreChange {
                            sequence,
                            kind: StoreChangeKind::Published(refresh),
                        },
                        visibility_transition: None,
                    });
                    self.counters.recorded_publishes =
                        self.counters.recorded_publishes.saturating_add(1);
                    return PublishOutcome::Recorded(sequence);
                }
                self.counters.refreshed_publishes =
                    self.counters.refreshed_publishes.saturating_add(1);
                PublishOutcome::Refreshed
            }
        } else {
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

            self.insert_entry(key, state);
            self.next_sequence = sequence;
            self.changes.push_back(retained_change);
            self.counters.recorded_publishes = self.counters.recorded_publishes.saturating_add(1);
            PublishOutcome::Recorded(sequence)
        }
    }

    /// Explicitly removes a stored entry before expiry and records a
    /// [`StoreChangeKind::Retracted`] change.
    ///
    /// Returns `Some(sequence)` when an active entry existed and was removed,
    /// or `None` when no entry was stored for `key`. Retraction frees all
    /// per-entry state immediately without retaining a tombstone.
    pub fn retract(&mut self, key: &SchemaEntryKey<Sc>) -> Option<u64> {
        let entry_id = *self.key_to_id.get(key)?;
        Some(self.retract_entry_by_id(entry_id))
    }

    /// Explicitly retracts all stored entries matching `scope` in deterministic
    /// entry insertion order, recording a [`StoreChangeKind::Retracted`] change
    /// for each removed entry, and returns how many entries were removed.
    ///
    /// Scoped variants (`Context`, `Subject`, `SubjectInContext`) use secondary
    /// indices directly without materializing snapshots or cloning facets.
    pub fn retract_scope(&mut self, scope: &SchemaWatchScope<Sc>) -> usize {
        let ids: Vec<u64> = self.scope_entry_ids(scope).collect();
        let count = ids.len();
        for id in ids {
            self.retract_entry_by_id(id);
        }
        count
    }

    /// Explicitly retracts all stored entries asserted by `origin` in
    /// deterministic entry insertion order (`O(k log n)` via the secondary
    /// origin index, where `k` is the number of entries from `origin` and `n`
    /// is the total number of stored entries), recording a
    /// [`StoreChangeKind::Retracted`] change for each removed entry and
    /// returning how many entries were removed.
    ///
    /// Intended for connection/session/supervisor disconnect teardown without
    /// scanning unrelated entries in the store.
    pub fn retract_origin(&mut self, origin: &Sc::Origin) -> usize {
        let ids: Vec<u64> = self
            .by_origin
            .get(origin)
            .map_or_else(Vec::new, |ids| ids.iter().copied().collect());
        let count = ids.len();
        for id in ids {
            self.retract_entry_by_id(id);
        }
        count
    }

    /// Explicitly retracts all stored entries whose `(address, origin)` key
    /// satisfies `predicate`, in deterministic entry insertion order, recording
    /// a [`StoreChangeKind::Retracted`] change for each removed entry and
    /// returning how many entries were removed.
    ///
    /// Evaluates `predicate` against borrowed entry keys before mutating the
    /// store, avoiding snapshot/facet cloning and leaving store state untouched
    /// if `predicate` panics. Useful for composite parent/subagent session
    /// teardown and workspace-move cleanup. For single-origin disconnect
    /// teardown, prefer [`Self::retract_origin`] (`O(k log n)`).
    pub fn retract_where<F>(&mut self, mut predicate: F) -> usize
    where
        F: FnMut(&SchemaEntryKey<Sc>) -> bool,
    {
        let ids: Vec<u64> = self
            .live_ids
            .iter()
            .copied()
            .filter(|id| {
                self.entries
                    .get(id)
                    .is_some_and(|entry| predicate(&entry.key))
            })
            .collect();

        let count = ids.len();
        for id in ids {
            self.retract_entry_by_id(id);
        }
        count
    }

    fn retract_entry_by_id(&mut self, entry_id: u64) -> u64 {
        let removed = self.remove_entry_by_id(entry_id);
        self.next_sequence = self.next_sequence.saturating_add(1);
        let sequence = self.next_sequence;
        self.changes.push_back(RetainedChange {
            change: StoreChange {
                sequence,
                kind: StoreChangeKind::Retracted(StoreRetracted::new(
                    removed.key,
                    removed.state.visibility,
                )),
            },
            visibility_transition: None,
        });
        self.counters.retracted_entries = self.counters.retracted_entries.saturating_add(1);
        sequence
    }

    /// Returns a zero-allocation borrowed [`EntryView`] for one stored entry
    /// (`O(1)`).
    #[must_use]
    pub fn entry(&self, key: &SchemaEntryKey<Sc>) -> Option<EntryView<'_, Sc>> {
        let entry_id = self.key_to_id.get(key)?;
        self.entries.get(entry_id).map(EntryView::new)
    }

    /// Returns a zero-allocation borrowed [`EntryView`] for one stored entry
    /// when the supplied visibility policy allows it (`O(1)`).
    #[must_use]
    pub fn entry_visible<P>(
        &self,
        key: &SchemaEntryKey<Sc>,
        visibility: &P,
    ) -> Option<EntryView<'_, Sc>>
    where
        P: VisibilityPolicy<Sc>,
    {
        let view = self.entry(key)?;
        let context = VisibilityContext::new(view.address(), view.origin(), view.visibility());
        visibility.allows(&context).then_some(view)
    }

    /// Returns a zero-allocation iterator of borrowed [`EntryView`]s matching
    /// `scope` in deterministic entry insertion order.
    ///
    /// The returned iterator borrows only `self` and does not capture the
    /// lifetime of `scope`.
    pub fn entries_in_scope<'a>(
        &'a self,
        scope: &SchemaWatchScope<Sc>,
    ) -> impl Iterator<Item = EntryView<'a, Sc>> + use<'a, Sc> {
        self.scope_entry_ids(scope)
            .filter_map(|id| self.entries.get(&id).map(EntryView::new))
    }

    /// Returns a zero-allocation iterator of visible borrowed [`EntryView`]s
    /// matching `scope` in deterministic entry insertion order.
    ///
    /// The returned iterator borrows only `self` and `visibility` and does not
    /// capture the lifetime of `scope`.
    pub fn entries_in_scope_visible<'a, P>(
        &'a self,
        scope: &SchemaWatchScope<Sc>,
        visibility: &'a P,
    ) -> impl Iterator<Item = EntryView<'a, Sc>> + use<'a, Sc, P>
    where
        P: VisibilityPolicy<Sc>,
    {
        self.entries_in_scope(scope).filter(|view| {
            let context = VisibilityContext::new(view.address(), view.origin(), view.visibility());
            visibility.allows(&context)
        })
    }

    /// Returns a zero-allocation iterator of borrowed [`EntryView`]s asserted
    /// by `origin` in deterministic entry insertion order using the secondary
    /// origin index.
    ///
    /// The returned iterator borrows only `self` and does not capture the
    /// lifetime of `origin`.
    pub fn entries_for_origin<'a>(
        &'a self,
        origin: &Sc::Origin,
    ) -> impl Iterator<Item = EntryView<'a, Sc>> + use<'a, Sc> {
        self.origin_entry_ids(origin)
            .filter_map(|id| self.entries.get(&id).map(EntryView::new))
    }

    /// Returns a zero-allocation iterator of visible borrowed [`EntryView`]s
    /// asserted by `origin` in deterministic entry insertion order using the
    /// secondary origin index.
    ///
    /// The returned iterator borrows only `self` and `visibility` and does not
    /// capture the lifetime of `origin`.
    pub fn entries_for_origin_visible<'a, P>(
        &'a self,
        origin: &Sc::Origin,
        visibility: &'a P,
    ) -> impl Iterator<Item = EntryView<'a, Sc>> + use<'a, Sc, P>
    where
        P: VisibilityPolicy<Sc>,
    {
        self.entries_for_origin(origin).filter(|view| {
            let context = VisibilityContext::new(view.address(), view.origin(), view.visibility());
            visibility.allows(&context)
        })
    }

    /// Returns a zero-allocation iterator of borrowed [`EntryView`]s for one
    /// exact address across origins in deterministic entry insertion order.
    ///
    /// The returned iterator borrows only `self` and does not capture the
    /// lifetime of `address`.
    pub fn entries_for_address<'a>(
        &'a self,
        address: &SchemaAddress<Sc>,
    ) -> impl Iterator<Item = EntryView<'a, Sc>> + use<'a, Sc> {
        let ids = self
            .by_address
            .get(address)
            .map_or(EntryIdIter::Empty, |set| EntryIdIter::Set(set.iter()));
        ids.filter_map(|id| self.entries.get(&id).map(EntryView::new))
    }

    /// Returns a materialized snapshot for one stored entry.
    #[must_use]
    pub fn snapshot(&self, key: &SchemaEntryKey<Sc>) -> Option<PresenceSnapshot<Sc>> {
        self.entry(key).map(|view| view.to_snapshot())
    }

    /// Returns a materialized snapshot for one stored entry when the supplied
    /// visibility policy allows it.
    #[must_use]
    pub fn snapshot_visible<P>(
        &self,
        key: &SchemaEntryKey<Sc>,
        visibility: &P,
    ) -> Option<PresenceSnapshot<Sc>>
    where
        P: VisibilityPolicy<Sc>,
    {
        self.entry_visible(key, visibility)
            .map(|view| view.to_snapshot())
    }

    /// Returns all stored snapshots for an addressed scope across origins.
    #[must_use]
    pub fn snapshots_for_address(&self, address: &SchemaAddress<Sc>) -> Vec<PresenceSnapshot<Sc>> {
        self.by_address
            .get(address)
            .map_or_else(Vec::new, |ids| self.materialize_ids(ids.iter().copied()))
    }

    /// Returns all visible stored snapshots for an addressed scope across
    /// origins.
    #[must_use]
    pub fn snapshots_for_address_visible<P>(
        &self,
        address: &SchemaAddress<Sc>,
        visibility: &P,
    ) -> Vec<PresenceSnapshot<Sc>>
    where
        P: VisibilityPolicy<Sc>,
    {
        self.by_address.get(address).map_or_else(Vec::new, |ids| {
            self.materialize_ids_visible(ids.iter().copied(), visibility)
        })
    }

    /// Returns all stored snapshots for a context across addresses and origins.
    #[must_use]
    pub fn snapshots_in_context(&self, context: &Sc::Context) -> Vec<PresenceSnapshot<Sc>> {
        self.by_context
            .get(context)
            .map_or_else(Vec::new, |ids| self.materialize_ids(ids.iter().copied()))
    }

    /// Returns all visible stored snapshots for a context across addresses and
    /// origins.
    #[must_use]
    pub fn snapshots_in_context_visible<P>(
        &self,
        context: &Sc::Context,
        visibility: &P,
    ) -> Vec<PresenceSnapshot<Sc>>
    where
        P: VisibilityPolicy<Sc>,
    {
        self.by_context.get(context).map_or_else(Vec::new, |ids| {
            self.materialize_ids_visible(ids.iter().copied(), visibility)
        })
    }

    /// Returns all stored snapshots for one subject across all contexts,
    /// resources, and origins.
    #[must_use]
    pub fn snapshots_for_subject(&self, subject: &Sc::Subject) -> Vec<PresenceSnapshot<Sc>> {
        self.by_subject
            .get(subject)
            .map_or_else(Vec::new, |ids| self.materialize_ids(ids.iter().copied()))
    }

    /// Returns all visible stored snapshots for one subject across all
    /// contexts, resources, and origins.
    #[must_use]
    pub fn snapshots_for_subject_visible<P>(
        &self,
        subject: &Sc::Subject,
        visibility: &P,
    ) -> Vec<PresenceSnapshot<Sc>>
    where
        P: VisibilityPolicy<Sc>,
    {
        self.by_subject.get(subject).map_or_else(Vec::new, |ids| {
            self.materialize_ids_visible(ids.iter().copied(), visibility)
        })
    }

    /// Returns all stored snapshots asserted by `origin` in deterministic
    /// entry insertion order using the secondary origin index.
    #[must_use]
    pub fn snapshots_for_origin(&self, origin: &Sc::Origin) -> Vec<PresenceSnapshot<Sc>> {
        self.entries_for_origin(origin)
            .map(|view| view.to_snapshot())
            .collect()
    }

    /// Returns all visible stored snapshots asserted by `origin` in
    /// deterministic entry insertion order using the secondary origin index.
    #[must_use]
    pub fn snapshots_for_origin_visible<P>(
        &self,
        origin: &Sc::Origin,
        visibility: &P,
    ) -> Vec<PresenceSnapshot<Sc>>
    where
        P: VisibilityPolicy<Sc>,
    {
        self.entries_for_origin_visible(origin, visibility)
            .map(|view| view.to_snapshot())
            .collect()
    }

    /// Returns all stored snapshots matching `scope` in deterministic entry
    /// insertion order.
    ///
    /// Scoped variants (`Context`, `Subject`, `SubjectInContext`) use secondary
    /// indices; [`WatchScope::All`] scans all stored entries and should be
    /// bounded by callers when materializing baselines across large stores.
    #[must_use]
    pub fn snapshots_in_scope(&self, scope: &SchemaWatchScope<Sc>) -> Vec<PresenceSnapshot<Sc>> {
        self.entries_in_scope(scope)
            .map(|view| view.to_snapshot())
            .collect()
    }

    /// Returns all visible stored snapshots matching `scope` in deterministic
    /// entry insertion order.
    ///
    /// Intended for atomic watcher baseline capture alongside
    /// [`Self::last_sequence`]. Scoped variants use secondary indices;
    /// [`WatchScope::All`] scans all stored entries and should be bounded by
    /// callers when materializing baselines across large stores.
    #[must_use]
    pub fn snapshots_in_scope_visible<P>(
        &self,
        scope: &SchemaWatchScope<Sc>,
        visibility: &P,
    ) -> Vec<PresenceSnapshot<Sc>>
    where
        P: VisibilityPolicy<Sc>,
    {
        self.entries_in_scope_visible(scope, visibility)
            .map(|view| view.to_snapshot())
            .collect()
    }

    /// Returns a projected summary for one subject in a context using the
    /// default subject projection policy.
    #[must_use]
    pub fn subject_summary_in_context(
        &self,
        subject: &Sc::Subject,
        context: &Sc::Context,
    ) -> Option<SubjectPresenceSummary<Sc>> {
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
        subject: &Sc::Subject,
        context: &Sc::Context,
        policy: &P,
    ) -> Option<SubjectPresenceSummary<Sc>>
    where
        P: SubjectProjectionPolicy<Sc>,
    {
        let snapshots = self.sequenced_snapshots_for_subject_in_context(subject, context);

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
        subject: &Sc::Subject,
        context: &Sc::Context,
        visibility: &P,
    ) -> Option<SubjectPresenceSummary<Sc>>
    where
        P: VisibilityPolicy<Sc>,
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
        subject: &Sc::Subject,
        context: &Sc::Context,
        visibility: &VP,
        policy: &PP,
    ) -> Option<SubjectPresenceSummary<Sc>>
    where
        VP: VisibilityPolicy<Sc>,
        PP: SubjectProjectionPolicy<Sc>,
    {
        let snapshots =
            self.sequenced_snapshots_for_subject_in_context_visible(subject, context, visibility);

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
        context: &Sc::Context,
    ) -> Vec<SubjectPresenceSummary<Sc>> {
        self.subject_summaries_in_context_with_policy(context, &DefaultSubjectProjectionPolicy)
    }

    /// Returns projected subject summaries for all subjects in a context using
    /// the provided subject projection policy.
    #[must_use]
    pub fn subject_summaries_in_context_with_policy<P>(
        &self,
        context: &Sc::Context,
        policy: &P,
    ) -> Vec<SubjectPresenceSummary<Sc>>
    where
        P: SubjectProjectionPolicy<Sc>,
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
        context: &Sc::Context,
        visibility: &P,
    ) -> Vec<SubjectPresenceSummary<Sc>>
    where
        P: VisibilityPolicy<Sc>,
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
        context: &Sc::Context,
        visibility: &VP,
        policy: &PP,
    ) -> Vec<SubjectPresenceSummary<Sc>>
    where
        VP: VisibilityPolicy<Sc>,
        PP: SubjectProjectionPolicy<Sc>,
    {
        group_snapshots_by_subject(self.sequenced_snapshots_in_context_visible(context, visibility))
            .into_iter()
            .map(|group| summarize_subject(group, policy))
            .collect()
    }

    /// Returns projected per-context summaries for one subject across all
    /// contexts using the default subject projection policy.
    #[must_use]
    pub fn subject_summaries_for_subject(
        &self,
        subject: &Sc::Subject,
    ) -> Vec<SubjectPresenceSummary<Sc>> {
        self.subject_summaries_for_subject_with_policy(subject, &DefaultSubjectProjectionPolicy)
    }

    /// Returns projected per-context summaries for one subject across all
    /// contexts using the provided subject projection policy.
    #[must_use]
    pub fn subject_summaries_for_subject_with_policy<P>(
        &self,
        subject: &Sc::Subject,
        policy: &P,
    ) -> Vec<SubjectPresenceSummary<Sc>>
    where
        P: SubjectProjectionPolicy<Sc>,
    {
        group_snapshots_by_context(self.sequenced_snapshots_for_subject(subject))
            .into_iter()
            .map(|group| summarize_subject(group, policy))
            .collect()
    }

    /// Returns visible projected per-context summaries for one subject across
    /// all contexts using the default subject projection policy.
    #[must_use]
    pub fn subject_summaries_for_subject_visible<P>(
        &self,
        subject: &Sc::Subject,
        visibility: &P,
    ) -> Vec<SubjectPresenceSummary<Sc>>
    where
        P: VisibilityPolicy<Sc>,
    {
        self.subject_summaries_for_subject_visible_with_policy(
            subject,
            visibility,
            &DefaultSubjectProjectionPolicy,
        )
    }

    /// Returns visible projected per-context summaries for one subject across
    /// all contexts using the provided visibility and projection policies.
    #[must_use]
    pub fn subject_summaries_for_subject_visible_with_policy<VP, PP>(
        &self,
        subject: &Sc::Subject,
        visibility: &VP,
        policy: &PP,
    ) -> Vec<SubjectPresenceSummary<Sc>>
    where
        VP: VisibilityPolicy<Sc>,
        PP: SubjectProjectionPolicy<Sc>,
    {
        group_snapshots_by_context(
            self.sequenced_snapshots_for_subject_visible(subject, visibility),
        )
        .into_iter()
        .map(|group| summarize_subject(group, policy))
        .collect()
    }

    /// Returns projected `(subject, context)` summaries for all entries
    /// matching `scope` using the default subject projection policy.
    ///
    /// Summaries preserve deterministic first-encounter entry insertion order.
    #[must_use]
    pub fn subject_summaries_in_scope(
        &self,
        scope: &SchemaWatchScope<Sc>,
    ) -> Vec<SubjectPresenceSummary<Sc>> {
        self.subject_summaries_in_scope_with_policy(scope, &DefaultSubjectProjectionPolicy)
    }

    /// Returns projected `(subject, context)` summaries for all entries
    /// matching `scope` using the provided subject projection policy.
    ///
    /// Summaries preserve deterministic first-encounter entry insertion order.
    #[must_use]
    pub fn subject_summaries_in_scope_with_policy<P>(
        &self,
        scope: &SchemaWatchScope<Sc>,
        policy: &P,
    ) -> Vec<SubjectPresenceSummary<Sc>>
    where
        P: SubjectProjectionPolicy<Sc>,
    {
        match scope {
            WatchScope::All => group_snapshots_by_subject_and_context(
                self.materialize_sequenced_ids(self.live_ids.iter().copied()),
            )
            .into_iter()
            .map(|group| summarize_subject(group, policy))
            .collect(),
            WatchScope::Context(context) => {
                self.subject_summaries_in_context_with_policy(context, policy)
            }
            WatchScope::Subject(subject) => {
                self.subject_summaries_for_subject_with_policy(subject, policy)
            }
            WatchScope::SubjectInContext { subject, context } => self
                .subject_summary_in_context_with_policy(subject, context, policy)
                .into_iter()
                .collect(),
        }
    }

    /// Returns visible projected `(subject, context)` summaries for all
    /// entries matching `scope` using the default subject projection policy.
    ///
    /// Summaries preserve deterministic first-encounter entry insertion order.
    #[must_use]
    pub fn subject_summaries_in_scope_visible<P>(
        &self,
        scope: &SchemaWatchScope<Sc>,
        visibility: &P,
    ) -> Vec<SubjectPresenceSummary<Sc>>
    where
        P: VisibilityPolicy<Sc>,
    {
        self.subject_summaries_in_scope_visible_with_policy(
            scope,
            visibility,
            &DefaultSubjectProjectionPolicy,
        )
    }

    /// Returns visible projected `(subject, context)` summaries for all
    /// entries matching `scope` using the provided visibility and projection
    /// policies.
    ///
    /// Summaries preserve deterministic first-encounter entry insertion order.
    #[must_use]
    pub fn subject_summaries_in_scope_visible_with_policy<VP, PP>(
        &self,
        scope: &SchemaWatchScope<Sc>,
        visibility: &VP,
        policy: &PP,
    ) -> Vec<SubjectPresenceSummary<Sc>>
    where
        VP: VisibilityPolicy<Sc>,
        PP: SubjectProjectionPolicy<Sc>,
    {
        match scope {
            WatchScope::All => group_snapshots_by_subject_and_context(
                self.materialize_sequenced_ids_visible(self.live_ids.iter().copied(), visibility),
            )
            .into_iter()
            .map(|group| summarize_subject(group, policy))
            .collect(),
            WatchScope::Context(context) => {
                self.subject_summaries_in_context_visible_with_policy(context, visibility, policy)
            }
            WatchScope::Subject(subject) => {
                self.subject_summaries_for_subject_visible_with_policy(subject, visibility, policy)
            }
            WatchScope::SubjectInContext { subject, context } => self
                .subject_summary_in_context_visible_with_policy(
                    subject, context, visibility, policy,
                )
                .into_iter()
                .collect(),
        }
    }

    /// Removes all entries with `deadline <= now` in deterministic
    /// `(deadline, insertion_order)` order, appends a [`StoreChangeKind::Expired`]
    /// record for each removed entry, and returns how many were pruned.
    ///
    /// `InMemoryStore` never expires entries implicitly on read; callers drive
    /// expiry on their own clock (typically using [`Self::next_expiry`] to
    /// schedule the next wake-up). Ordering by expiry deadline and internal
    /// insertion order keeps assigned sequence numbers deterministic without
    /// requiring [`Ord`] on key types, and skips non-expiring or future entries.
    pub fn expire(&mut self, now: Timestamp) -> usize {
        let mut removed_count = 0;

        while let Some(&(deadline, entry_id)) = self.by_expiry.first() {
            if deadline > now {
                break;
            }
            let removed = self.remove_entry_by_id(entry_id);
            self.next_sequence = self.next_sequence.saturating_add(1);
            self.changes.push_back(RetainedChange {
                change: StoreChange {
                    sequence: self.next_sequence,
                    kind: StoreChangeKind::Expired(StoreExpired::new(
                        removed.key,
                        removed.state.visibility,
                    )),
                },
                visibility_transition: None,
            });
            removed_count += 1;
        }

        self.counters.expired_entries = self
            .counters
            .expired_entries
            .saturating_add(removed_count as u64);

        removed_count
    }

    fn insert_entry(
        &mut self,
        key: SchemaEntryKey<Sc>,
        state: SnapshotState<Sc::Visibility, Sc::Extension>,
    ) {
        self.next_entry_id = self.next_entry_id.saturating_add(1);
        let id = self.next_entry_id;

        if let Expiry::At(deadline) = state.expiry {
            self.by_expiry.insert((deadline, id));
        }

        insert_bucket(&mut self.by_context, key.address.context.clone(), id);
        insert_bucket(&mut self.by_subject, key.address.subject.clone(), id);
        insert_bucket(&mut self.by_address, key.address.clone(), id);
        insert_bucket(&mut self.by_origin, key.origin.clone(), id);
        self.live_ids.insert(id);
        self.key_to_id.insert(key.clone(), id);
        self.entries.insert(
            id,
            StoredEntry {
                key,
                state,
                schema: PhantomData,
            },
        );
    }

    fn scope_entry_ids(&self, scope: &SchemaWatchScope<Sc>) -> EntryIdIter<'_> {
        match scope {
            WatchScope::All => EntryIdIter::Set(self.live_ids.iter()),
            WatchScope::Context(context) => self
                .by_context
                .get(context)
                .map_or(EntryIdIter::Empty, |ids| EntryIdIter::Set(ids.iter())),
            WatchScope::Subject(subject) => self
                .by_subject
                .get(subject)
                .map_or(EntryIdIter::Empty, |ids| EntryIdIter::Set(ids.iter())),
            WatchScope::SubjectInContext { subject, context } => {
                let (Some(subject_ids), Some(context_ids)) =
                    (self.by_subject.get(subject), self.by_context.get(context))
                else {
                    return EntryIdIter::Empty;
                };
                let (smaller, larger) = if subject_ids.len() <= context_ids.len() {
                    (subject_ids, context_ids)
                } else {
                    (context_ids, subject_ids)
                };
                EntryIdIter::Intersection {
                    smaller: smaller.iter(),
                    larger,
                }
            }
        }
    }

    fn origin_entry_ids(&self, origin: &Sc::Origin) -> EntryIdIter<'_> {
        self.by_origin
            .get(origin)
            .map_or(EntryIdIter::Empty, |ids| EntryIdIter::Set(ids.iter()))
    }

    fn update_expiry_index(&mut self, id: u64, old_expiry: Expiry, new_expiry: Expiry) {
        if old_expiry == new_expiry {
            return;
        }
        if let Expiry::At(deadline) = old_expiry {
            self.by_expiry.remove(&(deadline, id));
        }
        if let Expiry::At(deadline) = new_expiry {
            self.by_expiry.insert((deadline, id));
        }
    }

    fn remove_entry_by_id(&mut self, id: u64) -> StoredEntry<Sc> {
        let removed = self
            .entries
            .remove(&id)
            .expect("indexed entry id should still exist during removal");
        self.live_ids.remove(&id);
        self.key_to_id.remove(&removed.key);
        remove_bucket(&mut self.by_context, &removed.key.address.context, id);
        remove_bucket(&mut self.by_subject, &removed.key.address.subject, id);
        remove_bucket(&mut self.by_address, &removed.key.address, id);
        remove_bucket(&mut self.by_origin, &removed.key.origin, id);
        if let Expiry::At(deadline) = removed.state.expiry {
            self.by_expiry.remove(&(deadline, id));
        }
        removed
    }

    fn sequenced_snapshots_for_subject_in_context(
        &self,
        subject: &Sc::Subject,
        context: &Sc::Context,
    ) -> Vec<SequencedSnapshot<Sc>> {
        let (Some(subject_ids), Some(context_ids)) =
            (self.by_subject.get(subject), self.by_context.get(context))
        else {
            return Vec::new();
        };

        let (smaller, larger) = if subject_ids.len() <= context_ids.len() {
            (subject_ids, context_ids)
        } else {
            (context_ids, subject_ids)
        };

        self.materialize_sequenced_ids(smaller.iter().copied().filter(|id| larger.contains(id)))
    }

    fn sequenced_snapshots_for_subject_in_context_visible<P>(
        &self,
        subject: &Sc::Subject,
        context: &Sc::Context,
        visibility: &P,
    ) -> Vec<SequencedSnapshot<Sc>>
    where
        P: VisibilityPolicy<Sc>,
    {
        let (Some(subject_ids), Some(context_ids)) =
            (self.by_subject.get(subject), self.by_context.get(context))
        else {
            return Vec::new();
        };

        let (smaller, larger) = if subject_ids.len() <= context_ids.len() {
            (subject_ids, context_ids)
        } else {
            (context_ids, subject_ids)
        };

        self.materialize_sequenced_ids_visible(
            smaller.iter().copied().filter(|id| larger.contains(id)),
            visibility,
        )
    }

    fn sequenced_snapshots_in_context(&self, context: &Sc::Context) -> Vec<SequencedSnapshot<Sc>> {
        self.by_context.get(context).map_or_else(Vec::new, |ids| {
            self.materialize_sequenced_ids(ids.iter().copied())
        })
    }

    fn sequenced_snapshots_in_context_visible<P>(
        &self,
        context: &Sc::Context,
        visibility: &P,
    ) -> Vec<SequencedSnapshot<Sc>>
    where
        P: VisibilityPolicy<Sc>,
    {
        self.by_context.get(context).map_or_else(Vec::new, |ids| {
            self.materialize_sequenced_ids_visible(ids.iter().copied(), visibility)
        })
    }

    fn sequenced_snapshots_for_subject(&self, subject: &Sc::Subject) -> Vec<SequencedSnapshot<Sc>> {
        self.by_subject.get(subject).map_or_else(Vec::new, |ids| {
            self.materialize_sequenced_ids(ids.iter().copied())
        })
    }

    fn sequenced_snapshots_for_subject_visible<P>(
        &self,
        subject: &Sc::Subject,
        visibility: &P,
    ) -> Vec<SequencedSnapshot<Sc>>
    where
        P: VisibilityPolicy<Sc>,
    {
        self.by_subject.get(subject).map_or_else(Vec::new, |ids| {
            self.materialize_sequenced_ids_visible(ids.iter().copied(), visibility)
        })
    }

    fn materialize_ids<It>(&self, ids: It) -> Vec<PresenceSnapshot<Sc>>
    where
        It: IntoIterator<Item = u64>,
    {
        ids.into_iter()
            .filter_map(|id| self.entries.get(&id))
            .map(|entry| self.materialize_snapshot(&entry.key, &entry.state))
            .collect()
    }

    fn materialize_ids_visible<It, P>(&self, ids: It, visibility: &P) -> Vec<PresenceSnapshot<Sc>>
    where
        It: IntoIterator<Item = u64>,
        P: VisibilityPolicy<Sc>,
    {
        ids.into_iter()
            .filter_map(|id| self.entries.get(&id))
            .filter_map(|entry| {
                let vis_context = VisibilityContext::new(
                    &entry.key.address,
                    &entry.key.origin,
                    &entry.state.visibility,
                );
                visibility
                    .allows(&vis_context)
                    .then(|| self.materialize_snapshot(&entry.key, &entry.state))
            })
            .collect()
    }

    fn materialize_sequenced_ids<It>(&self, ids: It) -> Vec<SequencedSnapshot<Sc>>
    where
        It: IntoIterator<Item = u64>,
    {
        ids.into_iter()
            .filter_map(|id| self.entries.get(&id))
            .map(|entry| SequencedSnapshot {
                recorded_sequence: entry.state.last_recorded_sequence,
                snapshot: self.materialize_snapshot(&entry.key, &entry.state),
            })
            .collect()
    }

    fn materialize_sequenced_ids_visible<It, P>(
        &self,
        ids: It,
        visibility: &P,
    ) -> Vec<SequencedSnapshot<Sc>>
    where
        It: IntoIterator<Item = u64>,
        P: VisibilityPolicy<Sc>,
    {
        ids.into_iter()
            .filter_map(|id| self.entries.get(&id))
            .filter_map(|entry| {
                let vis_context = VisibilityContext::new(
                    &entry.key.address,
                    &entry.key.origin,
                    &entry.state.visibility,
                );
                visibility.allows(&vis_context).then(|| SequencedSnapshot {
                    recorded_sequence: entry.state.last_recorded_sequence,
                    snapshot: self.materialize_snapshot(&entry.key, &entry.state),
                })
            })
            .collect()
    }

    fn first_change_index_after(&self, since: u64) -> usize {
        self.changes
            .partition_point(|entry| entry.change.sequence <= since)
    }

    fn materialize_snapshot(
        &self,
        key: &SchemaEntryKey<Sc>,
        state: &SnapshotState<Sc::Visibility, Sc::Extension>,
    ) -> PresenceSnapshot<Sc> {
        materialize_snapshot(key, state)
    }

    fn ensure_retained_since(&self, since: u64) -> RetainedResult<()> {
        if since < self.retained_floor_sequence || since > self.last_sequence() {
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
        if sequence < self.retained_floor_sequence || sequence > self.last_sequence() {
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

fn materialize_snapshot<Sc>(
    key: &SchemaEntryKey<Sc>,
    state: &SnapshotState<Sc::Visibility, Sc::Extension>,
) -> PresenceSnapshot<Sc>
where
    Sc: PresenceSchema,
{
    let mut facets = Vec::with_capacity(
        usize::from(state.availability.is_some())
            + usize::from(state.activity.is_some())
            + usize::from(state.last_seen.is_some())
            + state.extensions.len(),
    );
    if let Some(availability) = state.availability {
        facets.push(PresenceFacet::Builtin(BuiltinFacet::Availability(
            availability,
        )));
    }
    if let Some(activity) = state.activity {
        facets.push(PresenceFacet::Builtin(BuiltinFacet::Activity(activity)));
    }
    if let Some(last_seen) = state.last_seen {
        facets.push(PresenceFacet::Builtin(BuiltinFacet::LastSeen(last_seen)));
    }
    for (_, facet) in &state.extensions {
        facets.push(PresenceFacet::Extension(facet.clone()));
    }

    PresenceSnapshot::new(
        key.address.clone(),
        key.origin.clone(),
        state.visibility.clone(),
        state.observed_at,
        state.expiry,
    )
    .with_facets(facets)
}

fn insert_bucket<K>(index: &mut HashMap<K, BTreeSet<u64>>, key: K, entry_id: u64)
where
    K: Eq + core::hash::Hash,
{
    match index.entry(key) {
        Entry::Occupied(mut entry) => {
            entry.get_mut().insert(entry_id);
        }
        Entry::Vacant(entry) => {
            let mut ids = BTreeSet::new();
            ids.insert(entry_id);
            entry.insert(ids);
        }
    }
}

fn remove_bucket<K>(index: &mut HashMap<K, BTreeSet<u64>>, key: &K, entry_id: u64)
where
    K: Eq + core::hash::Hash,
{
    let remove_key = if let Some(ids) = index.get_mut(key) {
        ids.remove(&entry_id);
        ids.is_empty()
    } else {
        false
    };
    if remove_key {
        index.remove(key);
    }
}

fn change_is_visible<Sc, P>(entry: &RetainedChange<Sc>, visibility: &P) -> bool
where
    Sc: PresenceSchema,
    P: VisibilityPolicy<Sc>,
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

fn visible_change_for<Sc, P>(entry: &RetainedChange<Sc>, visibility: &P) -> Option<StoreChange<Sc>>
where
    Sc: PresenceSchema,
    P: VisibilityPolicy<Sc>,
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
                        kind: StoreChangeKind::Hidden(StoreHidden::new(
                            PresenceEntryKey::new(update.address.clone(), update.origin.clone()),
                            transition.previous_visibility.clone(),
                        )),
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
        InMemoryStore, PresenceEntryKey, PublishOutcome, RefreshPolicy, RetainedStatus,
        StoreChange, StoreChangeKind, StoreExpired, StoreHidden, StoreRetracted,
        SubjectPresenceSummary, VisibilityContext, WatchScope, WatcherCursor, by_visibility_label,
    };
    use ruthere_core::{
        Activity, Availability, Expiry, ExtensionFacet, PresenceAddress, PresenceFacet,
        PresenceSchema, PresenceUpdate, Schema, Timestamp, Visibility,
    };

    type LabelSchema = Schema<u64, u64, u64, u64, &'static str>;
    type UnitSchema = Schema<u64, u64, u64, u64, ()>;
    type UnitDemoSchema = Schema<u64, u64, u64, u64, (), DemoFacet>;
    type LabelDemoSchema = Schema<u64, u64, u64, u64, &'static str, DemoFacet>;
    type StrLabelSchema =
        Schema<&'static str, &'static str, &'static str, &'static str, &'static str>;
    type StrUnitSchema = Schema<&'static str, &'static str, &'static str, &'static str, ()>;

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
        let mut store = InMemoryStore::<LabelSchema>::new();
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
        let mut store = InMemoryStore::<UnitSchema>::new();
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
        let mut store = InMemoryStore::<UnitSchema>::new();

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
        let mut store = InMemoryStore::<UnitDemoSchema>::new();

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
        let mut store = InMemoryStore::<LabelSchema>::new();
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
        let mut store = InMemoryStore::<UnitSchema>::new();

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
        let mut store = InMemoryStore::<UnitSchema>::new();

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
        let mut store = InMemoryStore::<UnitSchema>::new();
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
                ..
            }) if address == &expired_key && *origin == 100_u64
        ));
    }

    #[test]
    fn snapshot_visible_filters_hidden_entries() {
        let mut store = InMemoryStore::<LabelSchema>::new();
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
        let mut store = InMemoryStore::<LabelSchema>::new();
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
        let mut store = InMemoryStore::<LabelSchema>::new();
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
        let mut store = InMemoryStore::<LabelSchema>::new();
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
        let mut store = InMemoryStore::<LabelSchema>::new();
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
    fn borrowed_changes_and_explicit_windows_preserve_live_state_and_cursor_bounds() {
        let mut store = InMemoryStore::<UnitSchema>::new();
        assert_eq!(store.discard_changes(), 0);
        let beacon =
            ruthere_core::PresenceBeacon::<UnitSchema>::new(PresenceAddress::new(1, 2, Some(3)), 4);
        let key = PresenceEntryKey::from(&beacon);
        for t in 1..=4 {
            let update = beacon
                .update_at(Timestamp::new(t))
                .set_last_seen(Timestamp::new(t))
                .set_activity(if t % 2 == 0 {
                    Activity::Editing
                } else {
                    Activity::Idle
                });
            assert_eq!(key, PresenceEntryKey::from(&update));
            assert_eq!(store.publish(update), PublishOutcome::Recorded(t));
        }
        assert_eq!(store.compact_to_latest(u64::MAX), 0);
        assert_eq!(store.compact_to_latest(2), 2);
        assert_eq!(store.compact_to_latest(3), 0);
        assert_eq!(store.retained_floor_sequence(), 2);
        {
            let mut changes = store.iter_changes_since(2).unwrap();
            assert_eq!(changes.len(), 2);
            let first = changes.next().unwrap();
            assert!(core::ptr::eq(first, &store.changes[0].change));
            assert_eq!(first.sequence, 3);
            assert_eq!(changes.next_back().unwrap().sequence, 4);
        }
        assert_eq!(store.iter_changes_since(4).unwrap().len(), 0);
        for since in [1, 5] {
            assert_eq!(
                store.iter_changes_since(since).err(),
                Some(super::RetainedGap::new(since, 2, 4))
            );
        }

        let before = store.snapshot(&key).unwrap();
        assert_eq!(store.discard_changes(), 2);
        assert_eq!(store.retained_floor_sequence(), 4);
        assert_eq!(store.stats().compacted_changes, 4);
        assert_eq!(store.snapshot(&key), Some(before));
        assert_eq!(store.last_sequence(), 4);
        assert_eq!(store.retract(&key), Some(5));
        assert!(
            store
                .iter_changes_since(4)
                .unwrap()
                .next()
                .unwrap()
                .is_removal()
        );
        assert_eq!(store.compact_to_latest(0), 1);
        assert_eq!(store.discard_changes(), 0);
        assert_eq!(store.stats().retained_changes, 0);
        assert_eq!(store.stats().compacted_changes, 5);
    }

    #[test]
    fn compaction_surfaces_gap_and_requires_baseline_rebuild() {
        let mut store = InMemoryStore::<UnitSchema>::new();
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
        let mut store = InMemoryStore::<LabelDemoSchema>::new();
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
        let mut store = InMemoryStore::<UnitSchema>::new();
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

        let mut store = InMemoryStore::<Schema<u64, u64, u64, u64, (), MultiFacet>>::new();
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
        let mut store = InMemoryStore::<UnitSchema>::new();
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
        let mut store = InMemoryStore::<UnitSchema>::new();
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

        let mut store = InMemoryStore::<Schema<u64, u64, u64, u64, (), PanicFacet>>::new();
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
        assert_eq!(store.next_expiry(), None);
        assert_eq!(store.last_sequence(), 0);
        assert_eq!(store.stats(), crate::StoreStats::default());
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
        let stats_before = store.stats();
        let mut cursor = WatcherCursor::from_sequence(1);

        // 3. Panic during update after semantic change detection short-circuits
        //    (activity change plus expiry change to Never) leaves stored state,
        //    expiry index, sequence, stats, and watcher status consistent.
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
        assert_eq!(store.next_expiry(), Some(Timestamp::new(50)));
        assert_eq!(store.stats(), stats_before);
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
        assert_eq!(store.next_expiry(), None);
    }

    #[test]
    fn stale_observation_is_ignored_without_rewinding_state() {
        let mut store = InMemoryStore::<LabelSchema>::new();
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
        let mut store = InMemoryStore::<LabelSchema>::new();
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
                ..
            }) if retracted_key == &key
        ));
    }

    #[test]
    fn visibility_policy_can_enforce_origin_scoped_private_entries() {
        let mut store = InMemoryStore::<LabelSchema>::new();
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

        let same_origin_policy = |ctx: &VisibilityContext<'_, LabelSchema>| match ctx.visibility {
            Visibility::Public => true,
            Visibility::Private => *ctx.origin == 100_u64,
            Visibility::Restricted(..) => false,
        };
        let other_origin_policy = |ctx: &VisibilityContext<'_, LabelSchema>| match ctx.visibility {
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
        let mut store = InMemoryStore::<LabelSchema>::new();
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
                ..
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
        let mut store = InMemoryStore::<LabelDemoSchema>::new();
        let address = PresenceAddress::new(1_u64, 9_u64, Some(10_u64));
        let key = PresenceEntryKey::new(address.clone(), 100_u64);
        let public_only = by_visibility_label(|visibility: &Visibility<&'static str>| {
            matches!(visibility, Visibility::Public)
        });
        let owner_view = |ctx: &VisibilityContext<'_, LabelDemoSchema>| {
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
                ..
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

        type OriginMetaSchema = Schema<u64, u64, u64, OriginWithMeta, ()>;

        let mut store = InMemoryStore::<OriginMetaSchema>::new();
        let address = PresenceAddress::new(1_u64, 9_u64, Some(10_u64));
        let origin_team_a = OriginWithMeta { id: 1, team: "A" };
        let origin_team_b = OriginWithMeta { id: 1, team: "B" };
        let lookup_team_b = PresenceEntryKey::new(address.clone(), origin_team_b.clone());

        let team_a_policy = |ctx: &VisibilityContext<'_, OriginMetaSchema>| {
            matches!(ctx.visibility, Visibility::Public) && ctx.origin.team == "A"
        };
        let team_b_policy = |ctx: &VisibilityContext<'_, OriginMetaSchema>| {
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

        let mut store = InMemoryStore::<Schema<u64, u64, u64, u64, RoomLabel>>::new();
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
        let mut store = InMemoryStore::<LabelSchema>::new();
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

        type AgentSchema =
            Schema<&'static str, &'static str, &'static str, &'static str, (), AgentFacet>;

        struct SupervisorAndAttentionPolicy;

        impl SubjectProjectionPolicy<AgentSchema> for SupervisorAndAttentionPolicy {
            fn compare_dominance(
                &self,
                left: &PresenceSnapshot<AgentSchema>,
                right: &PresenceSnapshot<AgentSchema>,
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

        let mut store = InMemoryStore::<AgentSchema>::new();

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
        let mut store = InMemoryStore::<UnitSchema>::new();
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
    fn sequenced_heartbeat_preserves_semantic_ranking_and_canonical_fields() {
        let mut store =
            InMemoryStore::<UnitSchema>::new().with_refresh_policy(RefreshPolicy::Record);
        let report = |origin, time| {
            PresenceUpdate::new(
                PresenceAddress::new(1, 42, Some(origin)),
                origin,
                Visibility::Public,
                Timestamp::new(time),
                Expiry::At(Timestamp::new(time + 20)),
            )
            .set_activity(Activity::Acting)
        };
        store.publish(report(100, 1));
        store.publish(report(101, 2));
        let mut store = store.clone();
        assert_eq!(
            store.publish(
                report(100, 3)
                    .set_last_seen(Timestamp::new(2))
                    .set_last_seen(Timestamp::new(3))
            ),
            PublishOutcome::Recorded(3)
        );
        assert_eq!(store.publish(report(100, 2)), PublishOutcome::IgnoredStale);
        assert_eq!(
            store
                .subject_summary_in_context(&1, &42)
                .unwrap()
                .dominant_origin,
            101
        );
        let changes = store.changes_since(2).unwrap();
        let StoreChangeKind::Published(update) = &changes[0].kind else {
            panic!("expected published refresh")
        };
        assert_eq!(update.changes.len(), 1);
        assert_eq!(store.next_expiry(), Some(Timestamp::new(22)));
        assert_eq!(store.stats().recorded_publishes, 3);
        assert_eq!(store.stats().refreshed_publishes, 0);
        assert_eq!(store.stats().ignored_stale_publishes, 1);
        assert_eq!(store.expire(Timestamp::new(22)), 1);
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn heartbeat_does_not_flip_default_headline_on_tied_ranks() {
        let mut store = InMemoryStore::<UnitSchema>::new();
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

    #[test]
    fn cross_context_subject_queries_return_all_contexts_for_one_subject() {
        let mut store = InMemoryStore::<StrLabelSchema>::new();
        let team_view = by_visibility_label(|visibility: &Visibility<&'static str>| {
            matches!(
                visibility,
                Visibility::Public | Visibility::Restricted("team")
            )
        });

        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new("agent-1", "repo-a", Some("worktree-1")),
                "agent-self",
                Visibility::Public,
                Timestamp::new(10),
                Expiry::Never,
            )
            .set_activity(Activity::Editing),
        );
        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new("agent-1", "repo-a", Some("terminal-1")),
                "supervisor",
                Visibility::Public,
                Timestamp::new(11),
                Expiry::Never,
            )
            .set_activity(Activity::Observing),
        );
        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new("agent-1", "repo-b", Some("worktree-2")),
                "agent-self",
                Visibility::Restricted("team"),
                Timestamp::new(12),
                Expiry::Never,
            )
            .set_activity(Activity::Acting),
        );
        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new("agent-1", "repo-secret", Some("worktree-3")),
                "agent-self",
                Visibility::Private,
                Timestamp::new(13),
                Expiry::Never,
            )
            .set_activity(Activity::Acting),
        );
        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new("alice", "repo-a", Some("ide")),
                "editor",
                Visibility::Public,
                Timestamp::new(14),
                Expiry::Never,
            )
            .set_activity(Activity::Observing),
        );

        assert_eq!(store.snapshots_for_subject(&"agent-1").len(), 4);
        assert_eq!(
            store
                .snapshots_for_subject_visible(&"agent-1", &team_view)
                .len(),
            3
        );

        let mut all_summaries = store.subject_summaries_for_subject(&"agent-1");
        all_summaries.sort_by_key(|summary| summary.context);
        assert_eq!(all_summaries.len(), 3);
        assert_eq!(all_summaries[0].context, "repo-a");
        assert_eq!(all_summaries[0].resources.len(), 2);
        assert_eq!(all_summaries[0].activity, Some(Activity::Editing));
        assert_eq!(all_summaries[1].context, "repo-b");
        assert_eq!(all_summaries[2].context, "repo-secret");

        let mut visible_summaries =
            store.subject_summaries_for_subject_visible(&"agent-1", &team_view);
        visible_summaries.sort_by_key(|summary| summary.context);
        assert_eq!(visible_summaries.len(), 2);
        assert_eq!(visible_summaries[0].context, "repo-a");
        assert_eq!(visible_summaries[1].context, "repo-b");
    }

    #[test]
    fn expiry_index_tracks_next_expiry_and_expires_deterministically() {
        let mut store = InMemoryStore::<UnitSchema>::new();
        assert_eq!(store.next_expiry(), None);

        let addr_a = PresenceAddress::new(1_u64, 10_u64, Some(1_u64));
        let addr_b = PresenceAddress::new(2_u64, 10_u64, Some(2_u64));
        let addr_c = PresenceAddress::new(3_u64, 10_u64, Some(3_u64));

        // Insert out of deadline order: B(30), A(20), C(20).
        store.publish(
            PresenceUpdate::new(
                addr_b.clone(),
                100_u64,
                Visibility::Public,
                Timestamp::new(1),
                Expiry::At(Timestamp::new(30)),
            )
            .set_activity(Activity::Observing),
        );
        store.publish(
            PresenceUpdate::new(
                addr_a.clone(),
                101_u64,
                Visibility::Public,
                Timestamp::new(2),
                Expiry::At(Timestamp::new(20)),
            )
            .set_activity(Activity::Observing),
        );
        store.publish(
            PresenceUpdate::new(
                addr_c.clone(),
                102_u64,
                Visibility::Public,
                Timestamp::new(3),
                Expiry::At(Timestamp::new(20)),
            )
            .set_activity(Activity::Observing),
        );

        assert_eq!(store.next_expiry(), Some(Timestamp::new(20)));

        // A liveness-only refresh extends A's expiry from 20 to 40.
        let refreshed = store.publish(
            PresenceUpdate::new(
                addr_a.clone(),
                101_u64,
                Visibility::Public,
                Timestamp::new(10),
                Expiry::At(Timestamp::new(40)),
            )
            .set_last_seen(Timestamp::new(10)),
        );
        assert_eq!(refreshed, PublishOutcome::Refreshed);
        assert_eq!(store.next_expiry(), Some(Timestamp::new(20)));

        // Expire at t=35: C(20) expires before B(30); A(40) survives.
        let removed = store.expire(Timestamp::new(35));
        assert_eq!(removed, 2);
        assert_eq!(store.next_expiry(), Some(Timestamp::new(40)));

        let changes = store.changes_since(3).expect("changes should be queryable");
        assert_eq!(changes.len(), 2);
        assert!(matches!(
            &changes[0].kind,
            StoreChangeKind::Expired(StoreExpired { key, .. }) if key.address == addr_c
        ));
        assert!(matches!(
            &changes[1].kind,
            StoreChangeKind::Expired(StoreExpired { key, .. }) if key.address == addr_b
        ));

        // Retracting A clears the expiry index completely.
        assert!(
            store
                .retract(&PresenceEntryKey::new(addr_a, 101_u64))
                .is_some()
        );
        assert_eq!(store.next_expiry(), None);
        assert!(store.snapshots_in_context(&10_u64).is_empty());
        assert!(store.snapshots_for_subject(&1_u64).is_empty());
    }

    #[test]
    fn scoped_watcher_filters_by_context_and_subject_and_advances_cursor() {
        let mut store = InMemoryStore::<StrLabelSchema>::new();
        let public_only = by_visibility_label(|visibility: &Visibility<&'static str>| {
            matches!(visibility, Visibility::Public)
        });

        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new("alice", "repo-a", Some("ide")),
                "editor",
                Visibility::Public,
                Timestamp::new(1),
                Expiry::Never,
            )
            .set_activity(Activity::Editing),
        );
        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new("agent-1", "repo-b", Some("worker")),
                "agent-self",
                Visibility::Public,
                Timestamp::new(2),
                Expiry::Never,
            )
            .set_activity(Activity::Acting),
        );
        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new("agent-1", "repo-a", Some("worker")),
                "agent-self",
                Visibility::Restricted("team"),
                Timestamp::new(3),
                Expiry::Never,
            )
            .set_activity(Activity::Acting),
        );

        let repo_a_scope = WatchScope::Context("repo-a");
        let agent_scope = WatchScope::Subject("agent-1");
        let pair_scope = WatchScope::SubjectInContext {
            subject: "agent-1",
            context: "repo-b",
        };

        let mut repo_a_cursor = WatcherCursor::new();
        assert!(matches!(
            repo_a_cursor.status_visible_scoped(&store, &repo_a_scope, &public_only),
            RetainedStatus::Pending
        ));
        let repo_a_public = repo_a_cursor
            .poll_visible_scoped(&store, &repo_a_scope, &public_only)
            .expect("scoped poll should succeed");
        assert_eq!(repo_a_public.len(), 1);
        assert_eq!(repo_a_public[0].sequence, 1);
        assert_eq!(repo_a_cursor.sequence(), 3);

        let mut agent_cursor = WatcherCursor::new();
        let agent_changes = agent_cursor
            .poll_scoped(&store, &agent_scope)
            .expect("subject-scoped poll should succeed");
        assert_eq!(agent_changes.len(), 2);
        assert_eq!(agent_changes[0].sequence, 2);
        assert_eq!(agent_changes[1].sequence, 3);
        assert_eq!(agent_cursor.sequence(), 3);

        let mut pair_cursor = WatcherCursor::new();
        let pair_changes = pair_cursor
            .poll_scoped(&store, &pair_scope)
            .expect("subject-in-context poll should succeed");
        assert_eq!(pair_changes.len(), 1);
        assert_eq!(pair_changes[0].sequence, 2);
        assert_eq!(pair_cursor.sequence(), 3);

        // Compacting through #3 must not cause a gap for any of the active scoped cursors.
        store.compact_changes_through(3);
        assert!(matches!(
            repo_a_cursor.status_visible_scoped(&store, &repo_a_scope, &public_only),
            RetainedStatus::UpToDate
        ));
    }

    #[test]
    fn summary_ordering_is_deterministic_in_first_encounter_order() {
        let mut store = InMemoryStore::<StrUnitSchema>::new();

        // Publish subjects in a specific non-alphabetical order within one context,
        // and contexts in a specific non-alphabetical order for one subject.
        for (subject, context, observed_at) in [
            ("charlie", "ctx-z", 1_u64),
            ("alice", "ctx-z", 2),
            ("bob", "ctx-z", 3),
            ("charlie", "ctx-a", 4),
            ("charlie", "ctx-m", 5),
            ("alice", "ctx-z", 6),
        ] {
            store.publish(
                PresenceUpdate::new(
                    PresenceAddress::new(subject, context, Some("r1")),
                    "o1",
                    Visibility::Public,
                    Timestamp::new(observed_at),
                    Expiry::Never,
                )
                .set_activity(Activity::Acting),
            );
        }

        for _ in 0..8 {
            let subjects: Vec<_> = store
                .subject_summaries_in_context(&"ctx-z")
                .into_iter()
                .map(|summary| summary.subject)
                .collect();
            assert_eq!(subjects, alloc::vec!["charlie", "alice", "bob"]);

            let contexts: Vec<_> = store
                .subject_summaries_for_subject(&"charlie")
                .into_iter()
                .map(|summary| summary.context)
                .collect();
            assert_eq!(contexts, alloc::vec!["ctx-z", "ctx-a", "ctx-m"]);
        }
    }

    #[test]
    fn stats_track_live_gauges_and_lifecycle_counters() {
        use super::StoreStats;

        let mut store = InMemoryStore::<UnitSchema>::new();
        assert_eq!(store.stats(), StoreStats::default());

        let addr_a = PresenceAddress::new(1_u64, 10_u64, Some(1_u64));
        let addr_b = PresenceAddress::new(2_u64, 20_u64, Some(2_u64));

        // 1. Two recorded publishes (one expiring, one never-expiring).
        store.publish(
            PresenceUpdate::new(
                addr_a.clone(),
                100_u64,
                Visibility::Public,
                Timestamp::new(10),
                Expiry::At(Timestamp::new(50)),
            )
            .set_activity(Activity::Acting),
        );
        store.publish(
            PresenceUpdate::new(
                addr_b.clone(),
                101_u64,
                Visibility::Public,
                Timestamp::new(10),
                Expiry::Never,
            )
            .set_activity(Activity::Observing),
        );

        // 2. One liveness-only refresh on addr_a.
        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    addr_a.clone(),
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(20),
                    Expiry::At(Timestamp::new(60)),
                )
                .set_last_seen(Timestamp::new(20)),
            ),
            PublishOutcome::Refreshed
        );

        // 3. One stale update on addr_a.
        assert_eq!(
            store.publish(
                PresenceUpdate::new(
                    addr_a.clone(),
                    100_u64,
                    Visibility::Public,
                    Timestamp::new(15),
                    Expiry::At(Timestamp::new(40)),
                )
                .set_activity(Activity::Idle),
            ),
            PublishOutcome::IgnoredStale
        );

        // 4. Retract addr_b (#3), expire addr_a at t=60 (#4), compact through #2.
        assert_eq!(
            store.retract(&PresenceEntryKey::new(addr_b, 101_u64)),
            Some(3)
        );
        assert_eq!(store.expire(Timestamp::new(60)), 1);
        assert_eq!(store.compact_changes_through(2), 2);

        assert_eq!(
            store.stats(),
            StoreStats {
                active_entries: 0,
                active_contexts: 0,
                active_subjects: 0,
                expiring_entries: 0,
                retained_changes: 2,
                retained_floor_sequence: 2,
                last_sequence: 4,
                recorded_publishes: 2,
                refreshed_publishes: 1,
                ignored_stale_publishes: 1,
                retracted_entries: 1,
                expired_entries: 1,
                compacted_changes: 2,
            }
        );
    }

    #[test]
    fn bare_marker_schema_preserves_store_traits() {
        use core::fmt::Debug;

        struct BareSchema;

        impl PresenceSchema for BareSchema {
            type Subject = u64;
            type Context = u64;
            type Resource = u64;
            type Origin = u64;
            type Visibility = &'static str;
            type Extension = DemoFacet;
        }

        fn assert_store_traits<T: Clone + Debug + Default + Send + Sync>() {}
        fn assert_value_traits<T: Clone + Debug + Eq + PartialEq + Send + Sync>() {}

        assert_store_traits::<InMemoryStore<BareSchema>>();
        assert_value_traits::<StoreChange<BareSchema>>();
        assert_value_traits::<StoreChangeKind<BareSchema>>();
        assert_value_traits::<StoreExpired<BareSchema>>();
        assert_value_traits::<StoreRetracted<BareSchema>>();
        assert_value_traits::<StoreHidden<BareSchema>>();
        assert_value_traits::<SubjectPresenceSummary<BareSchema>>();
        assert_value_traits::<VisibilityContext<'_, BareSchema>>();
    }

    #[test]
    fn subject_summary_dominant_snapshot_matches_both_origin_and_resource() {
        let mut store = InMemoryStore::<UnitSchema>::new();

        // Same origin (100) asserts two resources for the same subject/context:
        // resource 1 (inserted first) is passive Observing; resource 2 is Editing.
        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(1_u64, 9_u64, Some(1_u64)),
                100_u64,
                Visibility::Public,
                Timestamp::new(10),
                Expiry::Never,
            )
            .set_activity(Activity::Observing),
        );
        store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(1_u64, 9_u64, Some(2_u64)),
                100_u64,
                Visibility::Public,
                Timestamp::new(11),
                Expiry::Never,
            )
            .set_activity(Activity::Editing),
        );

        let summary = store
            .subject_summary_in_context(&1_u64, &9_u64)
            .expect("summary should exist");
        let dominant = summary
            .dominant_snapshot()
            .expect("dominant snapshot should be present in summary resources");

        assert_eq!(summary.dominant_origin, 100_u64);
        assert_eq!(summary.dominant_resource, Some(2_u64));
        assert_eq!(dominant.address.resource, Some(2_u64));
        assert_eq!(dominant.activity(), Some(Activity::Editing));
    }

    #[test]
    fn snapshots_in_scope_returns_deterministic_filtered_baselines() {
        let mut store = InMemoryStore::<UnitSchema>::new();
        let _ = store.publish(PresenceUpdate::new(
            PresenceAddress::new(1_u64, 10_u64, Some(1)),
            100,
            Visibility::Public,
            Timestamp::new(1),
            Expiry::Never,
        ));
        let _ = store.publish(PresenceUpdate::new(
            PresenceAddress::new(1_u64, 20_u64, Some(2)),
            101,
            Visibility::Private,
            Timestamp::new(2),
            Expiry::Never,
        ));
        let _ = store.publish(PresenceUpdate::new(
            PresenceAddress::new(2_u64, 10_u64, Some(3)),
            102,
            Visibility::Public,
            Timestamp::new(3),
            Expiry::Never,
        ));

        let public_only =
            by_visibility_label(|vis: &Visibility<()>| matches!(vis, Visibility::Public));

        let all_unfiltered = store.snapshots_in_scope(&WatchScope::All);
        assert_eq!(
            all_unfiltered.len(),
            3,
            "WatchScope::All returns all entries"
        );
        assert_eq!(
            all_unfiltered.iter().map(|s| s.origin).collect::<Vec<_>>(),
            alloc::vec![100, 101, 102],
            "WatchScope::All preserves deterministic insertion order"
        );

        let all_visible = store.snapshots_in_scope_visible(&WatchScope::All, &public_only);
        assert_eq!(
            all_visible.iter().map(|s| s.origin).collect::<Vec<_>>(),
            alloc::vec![100, 102],
            "WatchScope::All visible omits private entries"
        );

        let ctx_visible = store.snapshots_in_scope_visible(&WatchScope::Context(10), &public_only);
        assert_eq!(
            ctx_visible.iter().map(|s| s.origin).collect::<Vec<_>>(),
            alloc::vec![100, 102],
            "WatchScope::Context filters to context 10"
        );

        let sub_unfiltered = store.snapshots_in_scope(&WatchScope::Subject(1));
        assert_eq!(
            sub_unfiltered.iter().map(|s| s.origin).collect::<Vec<_>>(),
            alloc::vec![100, 101],
            "WatchScope::Subject returns all contexts for subject 1"
        );

        let sub_ctx_visible = store.snapshots_in_scope_visible(
            &WatchScope::SubjectInContext {
                subject: 1,
                context: 10,
            },
            &public_only,
        );
        assert_eq!(
            sub_ctx_visible.iter().map(|s| s.origin).collect::<Vec<_>>(),
            alloc::vec![100],
            "WatchScope::SubjectInContext intersects subject and context"
        );
    }

    #[test]
    fn bounded_visible_scoped_poll_is_linear_across_catch_up() {
        let mut store = InMemoryStore::<UnitSchema>::new();
        for i in 1..=100_u64 {
            let _ = store.publish(PresenceUpdate::new(
                PresenceAddress::new(i, 10_u64, Some(i)),
                i,
                Visibility::Public,
                Timestamp::new(i),
                Expiry::Never,
            ));
        }

        let evals = core::cell::Cell::new(0_usize);
        let counting_policy = by_visibility_label(|_: &Visibility<()>| {
            evals.set(evals.get() + 1);
            true
        });

        let mut cursor = WatcherCursor::new();
        let mut delivered = 0_usize;
        while cursor.sequence() < store.last_sequence() {
            let batch = cursor
                .poll_visible_scoped_bounded(&store, &WatchScope::All, &counting_policy, 1)
                .expect("bounded poll should succeed");
            delivered += batch.len();
        }

        assert_eq!(delivered, 100, "all 100 visible changes must be delivered");
        assert_eq!(
            evals.get(),
            100,
            "bounded catch-up with batch size 1 must evaluate visibility linearly (100, not 5,050)"
        );
    }

    #[test]
    fn cursor_ahead_of_store_tail_surfaces_retained_gap_instead_of_up_to_date() {
        let mut store = InMemoryStore::<UnitSchema>::new();
        let _ = store.publish(PresenceUpdate::new(
            PresenceAddress::new(1_u64, 10_u64, Some(1)),
            100,
            Visibility::Public,
            Timestamp::new(1),
            Expiry::Never,
        ));
        assert_eq!(store.last_sequence(), 1);

        let public_only =
            by_visibility_label(|vis: &Visibility<()>| matches!(vis, Visibility::Public));
        let scope = WatchScope::Context(10);
        let expected_gap = super::RetainedGap::new(4, 0, 1);

        let mut cursor = WatcherCursor::from_sequence(4);
        assert_eq!(cursor.status(&store), RetainedStatus::Gap(expected_gap));
        assert_eq!(
            cursor.status_scoped(&store, &scope),
            RetainedStatus::Gap(expected_gap)
        );
        assert_eq!(
            cursor.status_visible(&store, &public_only),
            RetainedStatus::Gap(expected_gap)
        );
        assert_eq!(
            cursor.status_visible_scoped(&store, &scope, &public_only),
            RetainedStatus::Gap(expected_gap)
        );

        assert_eq!(cursor.poll(&store), Err(expected_gap));
        assert_eq!(cursor.poll_visible(&store, &public_only), Err(expected_gap));
        assert_eq!(cursor.poll_scoped(&store, &scope), Err(expected_gap));
        assert_eq!(
            cursor.poll_visible_scoped(&store, &scope, &public_only),
            Err(expected_gap)
        );
        assert_eq!(
            cursor.poll_visible_scoped_bounded(&store, &scope, &public_only, 8),
            Err(expected_gap)
        );
        assert_eq!(
            cursor.sequence(),
            4,
            "failed gap poll must leave cursor unchanged until caller rebuilds baseline"
        );

        // Rebuild from materialized baseline and reset cursor to store tail.
        let baseline = store.snapshots_in_scope_visible(&scope, &public_only);
        assert_eq!(baseline.len(), 1);
        cursor.reset_to(store.last_sequence());
        assert_eq!(cursor.status(&store), RetainedStatus::UpToDate);

        // Subsequent publication at seq #2 is observed cleanly (never silently skipped).
        let _ = store.publish(PresenceUpdate::new(
            PresenceAddress::new(2_u64, 10_u64, Some(2)),
            101,
            Visibility::Public,
            Timestamp::new(2),
            Expiry::Never,
        ));
        let changes = cursor
            .poll_visible_scoped(&store, &scope, &public_only)
            .expect("reset cursor must observe next publication");
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].sequence, 2);
    }

    #[test]
    fn store_change_accessors_report_address_origin_key_and_removal_across_all_variants() {
        let mut store = InMemoryStore::<LabelSchema>::new();
        let public_only =
            by_visibility_label(|vis: &Visibility<&'static str>| matches!(vis, Visibility::Public));

        let addr_a = PresenceAddress::new(1_u64, 10_u64, Some(100));
        let addr_b = PresenceAddress::new(2_u64, 10_u64, Some(200));
        let key_a = PresenceEntryKey::new(addr_a.clone(), 11);
        let key_b = PresenceEntryKey::new(addr_b.clone(), 22);

        // 1. Published (public)
        let _ = store.publish(PresenceUpdate::new(
            addr_a.clone(),
            11,
            Visibility::Public,
            Timestamp::new(1),
            Expiry::At(Timestamp::new(50)),
        ));
        // 2. Hidden (public -> private)
        let _ = store.publish(PresenceUpdate::new(
            addr_a.clone(),
            11,
            Visibility::Private,
            Timestamp::new(2),
            Expiry::At(Timestamp::new(50)),
        ));
        // 3. Revealed (private -> public)
        let _ = store.publish(PresenceUpdate::new(
            addr_a.clone(),
            11,
            Visibility::Public,
            Timestamp::new(3),
            Expiry::At(Timestamp::new(50)),
        ));
        // 4. Expired
        assert_eq!(store.expire(Timestamp::new(50)), 1);

        // 5. Published + 6. Retracted
        let _ = store.publish(PresenceUpdate::new(
            addr_b.clone(),
            22,
            Visibility::Public,
            Timestamp::new(51),
            Expiry::Never,
        ));
        assert!(store.retract(&key_b).is_some());

        let changes = store
            .changes_since_visible(0, &public_only)
            .expect("all 6 changes should be retained");
        assert_eq!(changes.len(), 6);

        // Published
        assert!(matches!(changes[0].kind, StoreChangeKind::Published(..)));
        assert_eq!(changes[0].address(), &addr_a);
        assert_eq!(changes[0].origin(), &11);
        assert_eq!(changes[0].entry_key(), key_a);
        assert!(!changes[0].is_removal());

        // Hidden
        assert!(matches!(changes[1].kind, StoreChangeKind::Hidden(..)));
        assert_eq!(changes[1].address(), &addr_a);
        assert_eq!(changes[1].origin(), &11);
        assert_eq!(changes[1].entry_key(), key_a);
        assert!(changes[1].is_removal());

        // Revealed
        assert!(matches!(changes[2].kind, StoreChangeKind::Revealed(..)));
        assert_eq!(changes[2].address(), &addr_a);
        assert_eq!(changes[2].origin(), &11);
        assert_eq!(changes[2].entry_key(), key_a);
        assert!(!changes[2].is_removal());

        // Expired
        assert!(matches!(changes[3].kind, StoreChangeKind::Expired(..)));
        assert_eq!(changes[3].address(), &addr_a);
        assert_eq!(changes[3].origin(), &11);
        assert_eq!(changes[3].entry_key(), key_a);
        assert!(changes[3].is_removal());

        // Retracted
        assert!(matches!(changes[5].kind, StoreChangeKind::Retracted(..)));
        assert_eq!(changes[5].address(), &addr_b);
        assert_eq!(changes[5].origin(), &22);
        assert_eq!(changes[5].entry_key(), key_b);
        assert!(changes[5].is_removal());
    }

    #[test]
    fn key_conversions_contains_key_and_len_in_scope_avoid_snapshot_cloning() {
        let mut store = InMemoryStore::<UnitSchema>::new();
        let update_1 = PresenceUpdate::<UnitSchema>::new(
            PresenceAddress::new(1_u64, 10_u64, Some(1)),
            100,
            Visibility::Public,
            Timestamp::new(1),
            Expiry::Never,
        );
        let update_2 = PresenceUpdate::<UnitSchema>::new(
            PresenceAddress::new(1_u64, 10_u64, Some(2)),
            100,
            Visibility::Public,
            Timestamp::new(2),
            Expiry::Never,
        );
        let update_3 = PresenceUpdate::<UnitSchema>::new(
            PresenceAddress::new(2_u64, 20_u64, None),
            200,
            Visibility::Public,
            Timestamp::new(3),
            Expiry::Never,
        );
        let key_1 = PresenceEntryKey::from(&update_1);
        let key_3 = PresenceEntryKey::from(&update_3);
        assert!(!store.contains_key(&key_1));

        let _ = store.publish(update_1);
        let _ = store.publish(update_2);
        let _ = store.publish(update_3);

        let snap_1 = store.snapshot(&key_1).expect("entry 1 should exist");
        assert_eq!(PresenceEntryKey::from(&snap_1), key_1);
        assert!(store.contains_key(&key_1));
        assert!(store.contains_key(&key_3));

        assert_eq!(store.len_in_scope(&WatchScope::All), 3);
        assert_eq!(store.len_in_scope(&WatchScope::Context(10)), 2);
        assert_eq!(store.len_in_scope(&WatchScope::Context(20)), 1);
        assert_eq!(store.len_in_scope(&WatchScope::Context(99)), 0);
        assert_eq!(store.len_in_scope(&WatchScope::Subject(1)), 2);
        assert_eq!(
            store.len_in_scope(&WatchScope::SubjectInContext {
                subject: 1,
                context: 10
            }),
            2
        );
        assert_eq!(
            store.len_in_scope(&WatchScope::SubjectInContext {
                subject: 1,
                context: 20
            }),
            0
        );
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn retract_where_panic_leaves_store_entries_and_counters_untouched() {
        extern crate std;

        use std::panic::{AssertUnwindSafe, catch_unwind};

        let mut store = InMemoryStore::<UnitSchema>::new();
        for (subject, origin) in [(1_u64, 100_u64), (2, 100), (3, 200)] {
            let _ = store.publish(
                PresenceUpdate::new(
                    PresenceAddress::new(subject, 10, Some(subject)),
                    origin,
                    Visibility::Public,
                    Timestamp::new(subject * 10),
                    Expiry::At(Timestamp::new(subject * 100)),
                )
                .set_activity(Activity::Editing),
            );
        }

        let stats_before = store.stats();
        let snapshots_before = store.snapshots_in_context(&10);

        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let _ = store.retract_where(|key| {
                assert_ne!(key.address.subject, 2, "simulated predicate panic");
                true
            });
        }));
        assert!(panicked.is_err(), "predicate should have panicked");

        assert_eq!(store.stats(), stats_before);
        assert_eq!(store.len(), 3);
        assert_eq!(store.entries_in_scope(&WatchScope::All).count(), 3);
        assert_eq!(store.len_for_origin(&100), 2);
        assert_eq!(store.len_for_origin(&200), 1);
        assert_eq!(store.snapshots_in_context(&10), snapshots_before);
        assert_eq!(store.last_sequence(), 3);
        assert_eq!(store.next_expiry(), Some(Timestamp::new(100)));
    }

    #[test]
    fn retract_scope_and_retract_where_emit_deterministic_retractions() {
        let mut store = InMemoryStore::<UnitSchema>::new();
        for (subject, context, resource, origin) in [
            (1_u64, 10_u64, None, 100_u64),
            (1, 10, Some(1), 100),
            (1, 20, Some(2), 100),
            (2, 10, None, 200),
            (2, 20, Some(3), 200),
            (3, 20, None, 100),
        ] {
            let _ = store.publish(PresenceUpdate::new(
                PresenceAddress::new(subject, context, resource),
                origin,
                Visibility::Public,
                Timestamp::new(10),
                Expiry::Never,
            ));
        }
        assert_eq!(store.len(), 6);
        assert_eq!(store.last_sequence(), 6);

        // Retract subject 1 in context 10 (2 entries: None and Some(1)).
        assert_eq!(
            store.retract_scope(&WatchScope::SubjectInContext {
                subject: 1,
                context: 10
            }),
            2
        );
        assert_eq!(store.len(), 4);
        assert_eq!(store.stats().retracted_entries, 2);

        // Retract all remaining entries from origin 100 via `retract_where`
        // (subject 1 ctx 20, subject 3 ctx 20) in deterministic insertion order.
        let before_where = store.last_sequence();
        assert_eq!(store.retract_where(|key| key.origin == 100), 2);
        assert_eq!(store.len(), 2);
        let where_changes = store
            .changes_since(before_where)
            .expect("retraction changes should be retained");
        assert_eq!(where_changes.len(), 2);
        assert!(where_changes.iter().all(StoreChange::is_removal));
        assert_eq!(where_changes[0].address().subject, 1);
        assert_eq!(where_changes[1].address().subject, 3);

        // Retract remaining entries in context 10 (subject 2 ctx 10).
        assert_eq!(store.retract_scope(&WatchScope::Context(10)), 1);
        assert_eq!(store.len(), 1);

        // Retract everything left via WatchScope::All.
        assert_eq!(store.retract_scope(&WatchScope::All), 1);
        assert!(store.is_empty());
        assert_eq!(store.stats().retracted_entries, 6);
    }

    #[test]
    fn subject_summaries_in_scope_groups_deterministically_across_all_scopes() {
        let mut store = InMemoryStore::<LabelSchema>::new();
        let public_only =
            by_visibility_label(|vis: &Visibility<&'static str>| matches!(vis, Visibility::Public));

        // Subject 1 in ctx 10 (two resources: public Observing + private Editing)
        let _ = store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(1_u64, 10_u64, Some(1)),
                100,
                Visibility::Public,
                Timestamp::new(1),
                Expiry::Never,
            )
            .set_activity(Activity::Observing),
        );
        let _ = store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(1_u64, 10_u64, Some(2)),
                100,
                Visibility::Private,
                Timestamp::new(2),
                Expiry::Never,
            )
            .set_activity(Activity::Editing),
        );
        // Subject 2 in ctx 20 (public Acting)
        let _ = store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(2_u64, 20_u64, Some(3)),
                200,
                Visibility::Public,
                Timestamp::new(3),
                Expiry::Never,
            )
            .set_activity(Activity::Acting),
        );
        // Subject 1 in ctx 20 (public Navigating)
        let _ = store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(1_u64, 20_u64, Some(4)),
                100,
                Visibility::Public,
                Timestamp::new(4),
                Expiry::Never,
            )
            .set_activity(Activity::Navigating),
        );

        let all = store.subject_summaries_in_scope(&WatchScope::All);
        assert_eq!(all.len(), 3);
        // First-encounter order: (1, 10), (2, 20), (1, 20)
        assert_eq!((all[0].subject, all[0].context), (1, 10));
        assert_eq!(all[0].activity, Some(Activity::Editing));
        assert_eq!(all[0].resources.len(), 2);
        assert_eq!((all[1].subject, all[1].context), (2, 20));
        assert_eq!((all[2].subject, all[2].context), (1, 20));

        // Visible projection hides private Editing resource for (1, 10)
        let all_visible = store.subject_summaries_in_scope_visible(&WatchScope::All, &public_only);
        assert_eq!(all_visible.len(), 3);
        assert_eq!(all_visible[0].activity, Some(Activity::Observing));
        assert_eq!(all_visible[0].resources.len(), 1);

        // Narrower scopes delegate cleanly
        let ctx_20 = store.subject_summaries_in_scope(&WatchScope::Context(20));
        assert_eq!(ctx_20.len(), 2);
        let subj_1 = store.subject_summaries_in_scope(&WatchScope::Subject(1));
        assert_eq!(subj_1.len(), 2);
        let exact = store.subject_summaries_in_scope(&WatchScope::SubjectInContext {
            subject: 1,
            context: 10,
        });
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].activity, Some(Activity::Editing));
    }

    #[test]
    fn by_origin_index_and_zero_allocation_entry_views_stay_consistent() {
        let mut store = InMemoryStore::<LabelDemoSchema>::new();
        let public_only =
            by_visibility_label(|vis: &Visibility<&'static str>| matches!(vis, Visibility::Public));

        let addr_1 = PresenceAddress::new(1_u64, 10_u64, Some(1));
        let addr_2 = PresenceAddress::new(2_u64, 10_u64, Some(2));
        let addr_3 = PresenceAddress::new(1_u64, 20_u64, Some(3));

        // Origin 100 asserts two entries (one public, one private) across contexts.
        let _ = store.publish(
            PresenceUpdate::new(
                addr_1.clone(),
                100,
                Visibility::Public,
                Timestamp::new(10),
                Expiry::At(Timestamp::new(60)),
            )
            .set_availability(Availability::Available)
            .set_activity(Activity::Editing)
            .set_last_seen(Timestamp::new(9))
            .set_extension(DemoFacet::Focus(42)),
        );
        let _ = store.publish(
            PresenceUpdate::new(
                addr_3.clone(),
                100,
                Visibility::Private,
                Timestamp::new(15),
                Expiry::Never,
            )
            .set_activity(Activity::Acting),
        );
        // Origin 200 asserts one public entry at addr_1 and one at addr_2.
        let _ = store.publish(
            PresenceUpdate::new(
                addr_1.clone(),
                200,
                Visibility::Public,
                Timestamp::new(12),
                Expiry::Never,
            )
            .set_activity(Activity::Observing),
        );
        let _ = store.publish(
            PresenceUpdate::new(
                addr_2.clone(),
                200,
                Visibility::Public,
                Timestamp::new(14),
                Expiry::Never,
            )
            .set_availability(Availability::Busy),
        );

        assert_eq!(store.len_for_origin(&100), 2);
        assert_eq!(store.len_for_origin(&200), 2);
        assert_eq!(store.len_for_origin(&999), 0);

        // Borrowed single-entry lookup matches owned snapshot without cloning.
        let key_1 = PresenceEntryKey::new(addr_1.clone(), 100);
        let view = store.entry(&key_1).expect("entry should exist");
        assert_eq!(view.key(), &key_1);
        assert_eq!(view.address(), &addr_1);
        assert_eq!(view.origin(), &100);
        assert_eq!(view.visibility(), &Visibility::Public);
        assert_eq!(view.observed_at(), Timestamp::new(10));
        assert_eq!(view.expiry(), Expiry::At(Timestamp::new(60)));
        assert!(!view.is_expired_by(Timestamp::new(59)));
        assert!(view.is_expired_by(Timestamp::new(60)));
        assert_eq!(view.availability(), Some(Availability::Available));
        assert_eq!(view.activity(), Some(Activity::Editing));
        assert_eq!(view.last_seen(), Some(Timestamp::new(9)));
        assert_eq!(
            view.extension_facet(&DemoFacetKind::Focus),
            Some(&DemoFacet::Focus(42))
        );
        assert_eq!(view.extension_facets().count(), 1);
        assert_eq!(view.facet_count(), 4);
        assert_eq!(view.to_snapshot(), store.snapshot(&key_1).unwrap());

        // Visibility-filtered single-entry and origin/address/scope iterators.
        let key_3 = PresenceEntryKey::new(addr_3.clone(), 100);
        assert!(store.entry(&key_3).is_some());
        assert!(store.entry_visible(&key_3, &public_only).is_none());

        assert_eq!(store.entries_for_address(&addr_1).count(), 2);
        assert_eq!(store.entries_for_origin(&100).count(), 2);
        assert_eq!(
            store.entries_for_origin_visible(&100, &public_only).count(),
            1
        );
        assert_eq!(store.snapshots_for_origin(&100).len(), 2);
        assert_eq!(
            store.snapshots_for_origin_visible(&100, &public_only).len(),
            1
        );
        assert_eq!(store.entries_in_scope(&WatchScope::All).count(), 4);
        assert_eq!(
            store
                .entries_in_scope_visible(&WatchScope::All, &public_only)
                .count(),
            3
        );
        assert_eq!(
            store
                .entries_in_scope(&WatchScope::SubjectInContext {
                    subject: 1,
                    context: 10
                })
                .count(),
            2
        );

        // Indexed disconnect teardown removes only origin 100's entries
        // in deterministic insertion order and prunes its bucket.
        let before = store.last_sequence();
        assert_eq!(store.retract_origin(&100), 2);
        assert_eq!(store.len_for_origin(&100), 0);
        assert_eq!(store.len_for_origin(&200), 2);
        assert_eq!(store.retract_origin(&100), 0);

        let changes = store
            .changes_since(before)
            .expect("origin retractions should be retained");
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].address(), &addr_1);
        assert_eq!(changes[1].address(), &addr_3);
        assert!(changes.iter().all(StoreChange::is_removal));
    }

    #[test]
    fn borrowed_iterators_do_not_capture_temporary_query_arguments() {
        use alloc::string::String;

        type OwnedSchema = Schema<String, String, String, String, String, DemoFacet>;

        fn collect_extensions<'a>(
            view: super::EntryView<'a, OwnedSchema>,
        ) -> impl Iterator<Item = &'a DemoFacet> + use<'a> {
            // Returning `view.extension_facets()` by value requires the iterator
            // to borrow only `'a`, not the local `view` binding.
            view.extension_facets()
        }

        let mut store = InMemoryStore::<OwnedSchema>::new();
        let _ = store.publish(
            PresenceUpdate::new(
                PresenceAddress::new(
                    String::from("alice"),
                    String::from("workspace"),
                    Some(String::from("src/lib.rs")),
                ),
                String::from("agent-1"),
                Visibility::Public,
                Timestamp::new(10),
                Expiry::Never,
            )
            .set_extension(DemoFacet::Focus(7)),
        );
        let public_only =
            by_visibility_label(|vis: &Visibility<String>| matches!(vis, Visibility::Public));

        // Each iterator must outlive the temporary query argument passed by reference.
        let scoped = store.entries_in_scope(&WatchScope::Context(String::from("workspace")));
        assert_eq!(scoped.count(), 1);

        let scoped_visible = store.entries_in_scope_visible(
            &WatchScope::Context(String::from("workspace")),
            &public_only,
        );
        assert_eq!(scoped_visible.count(), 1);

        let by_origin = store.entries_for_origin(&String::from("agent-1"));
        assert_eq!(by_origin.count(), 1);

        let by_origin_visible =
            store.entries_for_origin_visible(&String::from("agent-1"), &public_only);
        assert_eq!(by_origin_visible.count(), 1);

        let by_address = store.entries_for_address(&PresenceAddress::new(
            String::from("alice"),
            String::from("workspace"),
            Some(String::from("src/lib.rs")),
        ));
        assert_eq!(by_address.count(), 1);

        let view = store
            .entry(&PresenceEntryKey::new(
                PresenceAddress::new(
                    String::from("alice"),
                    String::from("workspace"),
                    Some(String::from("src/lib.rs")),
                ),
                String::from("agent-1"),
            ))
            .expect("entry should exist");
        assert_eq!(collect_extensions(view).count(), 1);
    }
}
