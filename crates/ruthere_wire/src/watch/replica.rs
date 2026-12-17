// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use core::fmt::{self, Debug};
use core::marker::PhantomData;

use hashbrown::HashMap;
use ruthere::{PresenceEntryKey, SchemaEntryKey, SchemaWatchScope, StoreChange, StoreChangeKind};
use ruthere_core::{
    Activity, Availability, BuiltinFacet, BuiltinFacetKind, Expiry, ExtensionFacet, FacetChange,
    PresenceFacet, PresenceFacetKind, PresenceSchema, PresenceSnapshot, PresenceUpdate,
    SchemaAddress, Timestamp, Visibility,
};

use crate::v1::{ResyncReason, WatchPosition, WireWatchEvent, WireWatchRequest, WireWatchScope};
use crate::{ClockDomain, WireError, WireLimits};

/// Synchronization state of a [`RemoteReplica`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ReplicaState {
    /// No baseline has been applied yet.
    Uninitialized,
    /// Synchronized with the authoritative server at this
    /// `(epoch, view, sequence)` position.
    Synced(WatchPosition),
    /// Local state was invalidated and must be replaced with a fresh baseline.
    NeedsResync(ResyncReason),
}

/// Diagnostic counters and gauges exposed by [`RemoteReplica::stats`].
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct ReplicaStats {
    /// Current number of live materialized snapshots in the replica.
    pub live_entries: usize,
    /// Total baselines successfully applied.
    pub baselines_applied: u64,
    /// Total delta batches successfully applied (including empty advances).
    pub deltas_applied: u64,
    /// Total individual store changes applied across all delta batches.
    pub changes_applied: u64,
    /// Total retried or duplicate delta batches ignored idempotently.
    pub duplicates_ignored: u64,
    /// Total delayed events from superseded subscription generations or older
    /// baseline positions ignored to prevent state rollback.
    pub stale_events_ignored: u64,
    /// Total resync transitions triggered by server events, epoch/view
    /// changes, sequence discontinuities, or explicit invalidation.
    pub resyncs_required: u64,
}

/// Outcome of applying one [`WireWatchEvent`] to a [`RemoteReplica`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ApplyOutcome {
    /// A full baseline replaced the replica's local snapshots.
    BaselineApplied {
        /// Authoritative position of the applied baseline.
        position: WatchPosition,
        /// Number of materialized snapshots in the baseline.
        snapshot_count: usize,
    },
    /// An incremental delta batch advanced the replica position.
    DeltaApplied {
        /// New authoritative position after applying the batch.
        position: WatchPosition,
        /// Number of individual store changes applied (may be `0` when advancing
        /// past invisible/out-of-scope changes).
        applied_changes: usize,
    },
    /// A previously applied delta batch was redelivered and ignored
    /// idempotently without mutating replica state.
    DuplicateIgnored,
    /// A delayed event from an earlier subscription generation or an older
    /// baseline within the same `(epoch, view)` was ignored without rolling
    /// back local state.
    StaleEventIgnored,
    /// Incremental replication could not continue; local entries were cleared,
    /// the expected subscription generation advanced, and the caller must
    /// request a fresh baseline.
    ResyncRequired(ResyncReason),
}

/// Error returned when an untrusted or out-of-state event cannot be applied to
/// a [`RemoteReplica`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplicaError {
    /// Wire validation failed against [`WireLimits`] or structural invariants.
    Wire(WireError),
    /// A delta batch arrived while the replica had no active baseline
    /// (`Uninitialized` or `NeedsResync`).
    DeltaBeforeBaseline,
    /// An event carried a subscription generation ahead of the replica's
    /// current expected generation.
    UnexpectedGeneration {
        /// Current expected subscription generation.
        expected: u64,
        /// Unsolicited future generation found on the event.
        actual: u64,
    },
}

impl fmt::Display for ReplicaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Wire(err) => write!(f, "invalid watch event: {err}"),
            Self::DeltaBeforeBaseline => {
                f.write_str("received incremental delta before a baseline was established")
            }
            Self::UnexpectedGeneration { expected, actual } => write!(
                f,
                "received watch event for unsolicited generation {actual} (expected <= {expected})"
            ),
        }
    }
}

impl core::error::Error for ReplicaError {}

impl From<WireError> for ReplicaError {
    fn from(err: WireError) -> Self {
        Self::Wire(err)
    }
}

type StoredExtension<E> = (<E as ExtensionFacet>::Kind, E);

struct ReplicaEntry<Sc>
where
    Sc: PresenceSchema,
{
    key: SchemaEntryKey<Sc>,
    visibility: Visibility<Sc::Visibility>,
    observed_at: Timestamp,
    expiry: Expiry,
    availability: Option<Availability>,
    activity: Option<Activity>,
    last_seen: Option<Timestamp>,
    /// Extension facets stored in deterministic first-insertion order; built-in
    /// facets are materialized in fixed canonical order (`Availability`,
    /// `Activity`, `LastSeen`) ahead of extensions, matching `InMemoryStore`.
    extensions: Vec<StoredExtension<Sc::Extension>>,
    schema: PhantomData<fn() -> Sc>,
}

impl<Sc> Clone for ReplicaEntry<Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        Self {
            key: self.key.clone(),
            visibility: self.visibility.clone(),
            observed_at: self.observed_at,
            expiry: self.expiry,
            availability: self.availability,
            activity: self.activity,
            last_seen: self.last_seen,
            extensions: self.extensions.clone(),
            schema: PhantomData,
        }
    }
}

impl<Sc> Debug for ReplicaEntry<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplicaEntry")
            .field("key", &self.key)
            .field("visibility", &self.visibility)
            .field("observed_at", &self.observed_at)
            .field("expiry", &self.expiry)
            .field("availability", &self.availability)
            .field("activity", &self.activity)
            .field("last_seen", &self.last_seen)
            .field("extensions", &self.extensions)
            .finish()
    }
}

impl<Sc> ReplicaEntry<Sc>
where
    Sc: PresenceSchema,
{
    fn from_snapshot(snapshot: PresenceSnapshot<Sc>) -> Self {
        let key = PresenceEntryKey::new(snapshot.address, snapshot.origin);
        let mut entry = Self {
            key,
            visibility: snapshot.visibility,
            observed_at: snapshot.observed_at,
            expiry: snapshot.expiry,
            availability: None,
            activity: None,
            last_seen: None,
            extensions: Vec::new(),
            schema: PhantomData,
        };
        for facet in snapshot.facets {
            match facet {
                PresenceFacet::Builtin(BuiltinFacet::Availability(value)) => {
                    entry.availability = Some(value);
                }
                PresenceFacet::Builtin(BuiltinFacet::Activity(value)) => {
                    entry.activity = Some(value);
                }
                PresenceFacet::Builtin(BuiltinFacet::LastSeen(value)) => {
                    entry.last_seen = Some(value);
                }
                PresenceFacet::Extension(ext) => {
                    let kind = ext.kind();
                    entry.upsert_extension(kind, ext);
                }
            }
        }
        entry
    }

    fn from_update(update: PresenceUpdate<Sc>) -> Self {
        let mut entry = Self {
            key: PresenceEntryKey::new(update.address, update.origin),
            visibility: update.visibility,
            observed_at: update.observed_at,
            expiry: update.expiry,
            availability: None,
            activity: None,
            last_seen: None,
            extensions: Vec::new(),
            schema: PhantomData,
        };
        entry.apply_changes(update.changes);
        entry
    }

    fn apply_update(&mut self, update: PresenceUpdate<Sc>) {
        // Preserve canonical stored visibility when incoming compares equal,
        // matching InMemoryStore semantics.
        if self.visibility != update.visibility {
            self.visibility = update.visibility;
        }
        self.observed_at = update.observed_at;
        self.expiry = update.expiry;
        self.apply_changes(update.changes);
    }

    fn apply_changes(&mut self, changes: Vec<FacetChange<Sc::Extension>>) {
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

    fn apply_single_change(&mut self, change: FacetChange<Sc::Extension>) {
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

    fn upsert_extension(
        &mut self,
        kind: <Sc::Extension as ExtensionFacet>::Kind,
        facet: Sc::Extension,
    ) {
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

    fn remove_extension(&mut self, kind: &<Sc::Extension as ExtensionFacet>::Kind) {
        if let Some(index) = self
            .extensions
            .iter()
            .position(|(stored_kind, _)| stored_kind == kind)
        {
            self.extensions.remove(index);
        }
    }

    fn to_snapshot(&self) -> PresenceSnapshot<Sc> {
        let mut facets = Vec::with_capacity(
            usize::from(self.availability.is_some())
                + usize::from(self.activity.is_some())
                + usize::from(self.last_seen.is_some())
                + self.extensions.len(),
        );
        if let Some(availability) = self.availability {
            facets.push(PresenceFacet::Builtin(BuiltinFacet::Availability(
                availability,
            )));
        }
        if let Some(activity) = self.activity {
            facets.push(PresenceFacet::Builtin(BuiltinFacet::Activity(activity)));
        }
        if let Some(last_seen) = self.last_seen {
            facets.push(PresenceFacet::Builtin(BuiltinFacet::LastSeen(last_seen)));
        }
        for (_, ext) in &self.extensions {
            facets.push(PresenceFacet::Extension(ext.clone()));
        }
        PresenceSnapshot::new(
            self.key.address.clone(),
            self.key.origin.clone(),
            self.visibility.clone(),
            self.observed_at,
            self.expiry,
        )
        .with_facets(facets)
    }
}

fn facet_change_kind<E: ExtensionFacet>(change: &FacetChange<E>) -> PresenceFacetKind<E::Kind> {
    match change {
        FacetChange::Set(facet) => facet.kind(),
        FacetChange::Clear(kind) => kind.clone(),
    }
}

/// Client-side materialized presence mirror driven by [`WireWatchEvent`]s.
///
/// `RemoteReplica` maintains an exact, deterministic copy of the visible
/// semantic presence state for one logical `(scope, visibility)` watch stream:
///
/// - Tracks a monotonic client subscription `generation`: every
///   [`Self::begin_request`] and [`Self::invalidate`] advances the expected
///   generation so delayed or reordered baselines/deltas from superseded
///   subscriptions (including broader baselines arriving after
///   `ScopeOrPolicyChanged`) are ignored cleanly.
/// - Guards against delayed baseline rollbacks within the same `(epoch, view)`
///   while still permitting legitimate server-restart recovery (`epoch` change
///   after resync).
/// - Applies incremental [`WireWatchEvent::Delta`] batches (`Published`,
///   `Expired`, `Retracted`, `Hidden`, `Revealed`), handling idempotent
///   duplicate redeliveries and partial-overlap retries cleanly.
/// - Materializes built-in facets in fixed canonical order (`Availability`,
///   `Activity`, `LastSeen`) ahead of extension facets, matching
///   `InMemoryStore`, so snapshot equality never depends on heartbeat history.
/// - Detects server epoch changes, view-token changes, and missing intervening
///   batches ([`ResyncReason::SequenceDiscontinuity`]), clearing stale local
///   state and transitioning to [`ReplicaState::NeedsResync`].
/// - **Liveness fields & heartbeat coalescing:** Because `InMemoryStore`
///   coalesces liveness-only refreshes (`PublishOutcome::Refreshed`) without
///   advancing the retained sequence, liveness-only fields (`observed_at`,
///   `expiry`, and `LastSeen`) on an incremental replica may lag behind the
///   server (or behind a freshly baselined replica) until a subsequent
///   recorded update carrying those fields or a fresh baseline arrives.
///   Semantic state (`visibility`, `Availability`, `Activity`, all extension
///   facets, and entry membership) always remains exact.
/// - **Never locally expires entries** via `snapshot.expiry`: expiry remains
///   authoritative on the server so coalesced `PublishOutcome::Refreshed`
///   heartbeats never cause false client-side evictions.
pub struct RemoteReplica<Sc>
where
    Sc: PresenceSchema,
{
    state: ReplicaState,
    expected_generation: u64,
    clock_domain: Option<ClockDomain>,
    next_entry_id: u64,
    entries: HashMap<u64, ReplicaEntry<Sc>>,
    key_to_id: HashMap<SchemaEntryKey<Sc>, u64>,
    live_ids: BTreeSet<u64>,
    stats: ReplicaStats,
}

impl<Sc> Default for RemoteReplica<Sc>
where
    Sc: PresenceSchema,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<Sc> RemoteReplica<Sc>
where
    Sc: PresenceSchema,
{
    /// Creates an empty, uninitialized remote replica starting at generation `0`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: ReplicaState::Uninitialized,
            expected_generation: 0,
            clock_domain: None,
            next_entry_id: 0,
            entries: HashMap::new(),
            key_to_id: HashMap::new(),
            live_ids: BTreeSet::new(),
            stats: ReplicaStats::default(),
        }
    }

    /// Returns the current synchronization state.
    #[must_use]
    pub const fn state(&self) -> ReplicaState {
        self.state
    }

    /// Returns the current expected subscription generation.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.expected_generation
    }

    /// Returns the currently synchronized [`WatchPosition`], if synced.
    #[must_use]
    pub const fn position(&self) -> Option<WatchPosition> {
        match self.state {
            ReplicaState::Synced(position) => Some(position),
            ReplicaState::Uninitialized | ReplicaState::NeedsResync(..) => None,
        }
    }

    /// Returns the [`ClockDomain`] advertised by the most recent baseline, if
    /// any.
    #[must_use]
    pub const fn clock_domain(&self) -> Option<ClockDomain> {
        self.clock_domain
    }

    /// Returns `true` when the replica holds a live synchronized baseline.
    #[must_use]
    pub const fn is_synced(&self) -> bool {
        matches!(self.state, ReplicaState::Synced(..))
    }

    /// Returns diagnostic counters and live entry gauge.
    #[must_use]
    pub fn stats(&self) -> ReplicaStats {
        ReplicaStats {
            live_entries: self.entries.len(),
            ..self.stats
        }
    }

    /// Returns the number of live materialized snapshots in the replica.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when the replica currently holds no materialized
    /// snapshots.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Advances the subscription generation and builds the next
    /// [`WireWatchRequest`] for `scope`:
    ///
    /// - [`WireWatchRequest::Resume`] when currently [`ReplicaState::Synced`].
    /// - [`WireWatchRequest::Subscribe`] when [`ReplicaState::Uninitialized`]
    ///   or [`ReplicaState::NeedsResync`].
    ///
    /// Advancing the generation on every new request ensures delayed events
    /// from earlier connections or invalidated scopes are ignored cleanly.
    #[must_use]
    pub fn begin_request(&mut self, scope: &SchemaWatchScope<Sc>) -> WireWatchRequest<Sc> {
        self.expected_generation = self.expected_generation.saturating_add(1);
        let generation = self.expected_generation;
        let wire_scope = WireWatchScope::from_canonical(scope);
        match self.state {
            ReplicaState::Synced(position) => WireWatchRequest::Resume {
                generation,
                scope: wire_scope,
                position,
            },
            ReplicaState::Uninitialized | ReplicaState::NeedsResync(..) => {
                WireWatchRequest::Subscribe {
                    generation,
                    scope: wire_scope,
                }
            }
        }
    }

    /// Explicitly invalidates local state (for example when the caller widens
    /// its watch scope or changes observer permissions), clears local entries,
    /// and immediately advances the expected subscription generation so no
    /// delayed baseline or delta from the invalidated generation can be
    /// reapplied.
    pub fn invalidate(&mut self, reason: ResyncReason) {
        self.clear_entries();
        self.state = ReplicaState::NeedsResync(reason);
        self.expected_generation = self.expected_generation.saturating_add(1);
        self.stats.resyncs_required = self.stats.resyncs_required.saturating_add(1);
    }

    /// Validates and applies one [`WireWatchEvent`] from the server.
    ///
    /// Subscription generation and wire validation run before mutating replica
    /// state so delayed or malformed frames never corrupt or roll back the
    /// replica.
    ///
    /// Use [`Self::apply_event_with_changes`] when you also need the exact
    /// canonical [`StoreChange`] records applied from an incremental delta
    /// batch (for example to drive notification feeds or transition diffs).
    pub fn apply_event(
        &mut self,
        event: WireWatchEvent<Sc>,
        limits: &WireLimits,
    ) -> Result<ApplyOutcome, ReplicaError> {
        let (outcome, _) = self.apply_event_inner(event, limits, false)?;
        Ok(outcome)
    }

    /// Validates and applies one [`WireWatchEvent`] from the server, also
    /// returning the exact canonical [`StoreChange`] records applied from a
    /// [`WireWatchEvent::Delta`] batch.
    ///
    /// For partially overlapping retry batches, only changes strictly beyond
    /// the replica's previous sequence are applied and returned, so the
    /// returned vector length always matches `applied_changes` in
    /// [`ApplyOutcome::DeltaApplied`]. For non-delta outcomes (`BaselineApplied`,
    /// `DuplicateIgnored`, `StaleEventIgnored`, `ResyncRequired`), the returned
    /// vector is empty.
    pub fn apply_event_with_changes(
        &mut self,
        event: WireWatchEvent<Sc>,
        limits: &WireLimits,
    ) -> Result<(ApplyOutcome, Vec<StoreChange<Sc>>), ReplicaError> {
        self.apply_event_inner(event, limits, true)
    }

    fn apply_event_inner(
        &mut self,
        event: WireWatchEvent<Sc>,
        limits: &WireLimits,
        collect_changes: bool,
    ) -> Result<(ApplyOutcome, Vec<StoreChange<Sc>>), ReplicaError> {
        let event_generation = event.generation();
        if event_generation < self.expected_generation {
            self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
            return Ok((ApplyOutcome::StaleEventIgnored, Vec::new()));
        }
        if event_generation > self.expected_generation {
            return Err(ReplicaError::UnexpectedGeneration {
                expected: self.expected_generation,
                actual: event_generation,
            });
        }

        match event {
            WireWatchEvent::Baseline(baseline) => {
                let (position, clock_domain, snapshots) = baseline.try_into_canonical(limits)?;

                // Once synchronized in this generation, the generation is bound
                // to its established (epoch, view) and cannot be rolled back or
                // rebound to a different epoch or view without an explicit
                // resync and fresh subscription generation.
                if let ReplicaState::Synced(current) = self.state
                    && (position.epoch != current.epoch
                        || position.view != current.view
                        || position.sequence <= current.sequence)
                {
                    self.stats.stale_events_ignored =
                        self.stats.stale_events_ignored.saturating_add(1);
                    return Ok((ApplyOutcome::StaleEventIgnored, Vec::new()));
                }

                let snapshot_count = snapshots.len();
                self.clear_entries();
                for snapshot in snapshots {
                    self.insert_entry(ReplicaEntry::from_snapshot(snapshot));
                }
                self.clock_domain = Some(clock_domain);
                self.state = ReplicaState::Synced(position);
                self.stats.baselines_applied = self.stats.baselines_applied.saturating_add(1);
                Ok((
                    ApplyOutcome::BaselineApplied {
                        position,
                        snapshot_count,
                    },
                    Vec::new(),
                ))
            }
            WireWatchEvent::Delta(batch) => {
                let (from, to, changes) = batch.try_into_canonical(limits)?;
                let ReplicaState::Synced(current) = self.state else {
                    return Err(ReplicaError::DeltaBeforeBaseline);
                };

                if from.epoch != current.epoch {
                    let reason = ResyncReason::EpochMismatch {
                        requested_epoch: current.epoch,
                        current_epoch: from.epoch,
                    };
                    self.invalidate(reason);
                    return Ok((ApplyOutcome::ResyncRequired(reason), Vec::new()));
                }

                if from.view != current.view {
                    let reason = ResyncReason::ScopeOrPolicyChanged;
                    self.invalidate(reason);
                    return Ok((ApplyOutcome::ResyncRequired(reason), Vec::new()));
                }

                // Exact up-to-date poll with no new sequence advance.
                if from.sequence == current.sequence
                    && to.sequence == current.sequence
                    && changes.is_empty()
                {
                    self.stats.deltas_applied = self.stats.deltas_applied.saturating_add(1);
                    return Ok((
                        ApplyOutcome::DeltaApplied {
                            position: current,
                            applied_changes: 0,
                        },
                        Vec::new(),
                    ));
                }

                // Pure duplicate redelivery already covered by current.sequence.
                if to.sequence <= current.sequence {
                    self.stats.duplicates_ignored = self.stats.duplicates_ignored.saturating_add(1);
                    return Ok((ApplyOutcome::DuplicateIgnored, Vec::new()));
                }

                // Discontinuity: an intervening batch was missed in transit.
                if from.sequence > current.sequence {
                    let reason = ResyncReason::SequenceDiscontinuity {
                        expected_sequence: current.sequence,
                        received_from: from.sequence,
                        received_to: to.sequence,
                    };
                    self.invalidate(reason);
                    return Ok((ApplyOutcome::ResyncRequired(reason), Vec::new()));
                }

                // Apply only changes strictly beyond current.sequence so
                // partially overlapping retries are idempotent.
                let mut applied_changes = 0;
                let mut reported = if collect_changes {
                    Vec::with_capacity(changes.len())
                } else {
                    Vec::new()
                };
                for change in changes {
                    if change.sequence <= current.sequence {
                        continue;
                    }
                    if collect_changes {
                        reported.push(change.clone());
                    }
                    self.apply_store_change(change.kind);
                    applied_changes += 1;
                }

                self.state = ReplicaState::Synced(to);
                self.stats.deltas_applied = self.stats.deltas_applied.saturating_add(1);
                self.stats.changes_applied = self
                    .stats
                    .changes_applied
                    .saturating_add(applied_changes as u64);

                Ok((
                    ApplyOutcome::DeltaApplied {
                        position: to,
                        applied_changes,
                    },
                    reported,
                ))
            }
            WireWatchEvent::ResyncRequired { reason, .. } => {
                self.invalidate(reason);
                Ok((ApplyOutcome::ResyncRequired(reason), Vec::new()))
            }
        }
    }

    /// Returns `true` when an entry is currently present in the replica for
    /// `key` (`O(1)`).
    #[must_use]
    pub fn contains_key(&self, key: &SchemaEntryKey<Sc>) -> bool {
        self.key_to_id.contains_key(key)
    }

    /// Returns the materialized snapshot for one exact `(address, origin)` key,
    /// if present.
    #[must_use]
    pub fn snapshot(&self, key: &SchemaEntryKey<Sc>) -> Option<PresenceSnapshot<Sc>> {
        let id = self.key_to_id.get(key)?;
        self.entries.get(id).map(ReplicaEntry::to_snapshot)
    }

    /// Returns all materialized snapshots in deterministic insertion order.
    #[must_use]
    pub fn snapshots(&self) -> Vec<PresenceSnapshot<Sc>> {
        self.live_ids
            .iter()
            .filter_map(|id| self.entries.get(id).map(ReplicaEntry::to_snapshot))
            .collect()
    }

    /// Returns all materialized snapshots for one context in deterministic
    /// order.
    #[must_use]
    pub fn snapshots_in_context(&self, context: &Sc::Context) -> Vec<PresenceSnapshot<Sc>> {
        self.live_ids
            .iter()
            .filter_map(|id| {
                let entry = self.entries.get(id)?;
                (&entry.key.address.context == context).then(|| entry.to_snapshot())
            })
            .collect()
    }

    /// Returns all materialized snapshots for one subject across all contexts
    /// in deterministic order.
    #[must_use]
    pub fn snapshots_for_subject(&self, subject: &Sc::Subject) -> Vec<PresenceSnapshot<Sc>> {
        self.live_ids
            .iter()
            .filter_map(|id| {
                let entry = self.entries.get(id)?;
                (&entry.key.address.subject == subject).then(|| entry.to_snapshot())
            })
            .collect()
    }

    /// Returns all materialized snapshots for one exact address across origins
    /// in deterministic order.
    #[must_use]
    pub fn snapshots_for_address(&self, address: &SchemaAddress<Sc>) -> Vec<PresenceSnapshot<Sc>> {
        self.live_ids
            .iter()
            .filter_map(|id| {
                let entry = self.entries.get(id)?;
                (&entry.key.address == address).then(|| entry.to_snapshot())
            })
            .collect()
    }

    fn apply_store_change(&mut self, kind: StoreChangeKind<Sc>) {
        match kind {
            StoreChangeKind::Published(update) => {
                let key = PresenceEntryKey::new(update.address.clone(), update.origin.clone());
                if let Some(&id) = self.key_to_id.get(&key) {
                    if let Some(entry) = self.entries.get_mut(&id) {
                        entry.apply_update(update);
                    }
                } else {
                    self.insert_entry(ReplicaEntry::from_update(update));
                }
            }
            StoreChangeKind::Revealed(snapshot) => {
                let key = PresenceEntryKey::new(snapshot.address.clone(), snapshot.origin.clone());
                if let Some(&id) = self.key_to_id.get(&key) {
                    self.entries
                        .insert(id, ReplicaEntry::from_snapshot(snapshot));
                } else {
                    self.insert_entry(ReplicaEntry::from_snapshot(snapshot));
                }
            }
            StoreChangeKind::Expired(meta) => {
                self.remove_by_key(&meta.key);
            }
            StoreChangeKind::Retracted(meta) => {
                self.remove_by_key(&meta.key);
            }
            StoreChangeKind::Hidden(meta) => {
                self.remove_by_key(&meta.key);
            }
        }
    }

    fn insert_entry(&mut self, entry: ReplicaEntry<Sc>) {
        self.next_entry_id = self.next_entry_id.saturating_add(1);
        let id = self.next_entry_id;
        self.key_to_id.insert(entry.key.clone(), id);
        self.live_ids.insert(id);
        self.entries.insert(id, entry);
    }

    fn remove_by_key(&mut self, key: &SchemaEntryKey<Sc>) {
        if let Some(id) = self.key_to_id.remove(key) {
            self.live_ids.remove(&id);
            self.entries.remove(&id);
        }
    }

    fn clear_entries(&mut self) {
        self.entries.clear();
        self.key_to_id.clear();
        self.live_ids.clear();
    }
}

impl<Sc> Clone for RemoteReplica<Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        Self {
            state: self.state,
            expected_generation: self.expected_generation,
            clock_domain: self.clock_domain,
            next_entry_id: self.next_entry_id,
            entries: self.entries.clone(),
            key_to_id: self.key_to_id.clone(),
            live_ids: self.live_ids.clone(),
            stats: self.stats,
        }
    }
}

impl<Sc> Debug for RemoteReplica<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteReplica")
            .field("state", &self.state)
            .field("expected_generation", &self.expected_generation)
            .field("clock_domain", &self.clock_domain)
            .field("entries", &self.entries.len())
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}
