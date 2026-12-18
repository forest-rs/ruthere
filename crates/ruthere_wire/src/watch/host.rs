// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use alloc::vec::Vec;
use core::fmt::{self, Debug};
use core::hash::{BuildHasher, Hash, Hasher};

use hashbrown::{DefaultHashBuilder, HashSet};
use ruthere::{
    PresenceEntryKey, PresenceServer, PublishOutcome, SchemaEntryKey, SchemaWatchScope, StoreStats,
    VisibilityPolicy, WatchScope,
};
use ruthere_core::{
    BuiltinFacetKind, ExtensionFacet, FacetChange, PresenceFacetKind, PresenceSchema,
    PresenceUpdate, Timestamp,
};

use crate::v1::{
    ResyncReason, ViewToken, WatchPosition, WireBaseline, WireDeltaBatch, WireSnapshot,
    WireWatchEvent, WireWatchRequest,
};
use crate::{ClockDomain, WireError, WireLimitKind, WireLimits};

/// Progress of one server-side subscription that sends only visible changes.
///
/// Create a cursor from the generation and position of the initial baseline,
/// then call [`WatchHost::poll_changed`] before compacting history. Empty
/// polls advance the scan position without changing the position known to
/// the receiver. The next visible delta bridges only those checked ranges.
///
/// This is local delivery state. On reconnect use the receiver's actual
/// [`WatchPosition`] in [`WireWatchRequest::Resume`].
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct WatchDeliveryCursor {
    generation: u64,
    emitted: WatchPosition,
    scanned_sequence: u64,
}

impl WatchDeliveryCursor {
    /// Starts at the baseline or last delta queued for this generation.
    #[must_use]
    pub const fn new(generation: u64, position: WatchPosition) -> Self {
        Self {
            generation,
            emitted: position,
            scanned_sequence: position.sequence,
        }
    }

    /// Returns the subscription generation for [`WatchHost::invalidate_session`].
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// The position through which the host has checked visibility. History
    /// through this point may be compacted for this subscription.
    #[must_use]
    pub const fn scanned_position(&self) -> WatchPosition {
        WatchPosition {
            sequence: self.scanned_sequence,
            ..self.emitted
        }
    }

    /// The end of the last batch returned for delivery, initially the baseline.
    /// This does not imply a transport acknowledgment.
    #[must_use]
    pub const fn emitted_position(&self) -> WatchPosition {
        self.emitted
    }
}

/// Server-side watch coordinator wrapping a [`PresenceServer`] with an explicit
/// restart epoch, [`ClockDomain`], view-token derivation, and [`WireLimits`].
///
/// `WatchHost` owns no transport connections or authentication logic: callers
/// derive the observer's [`VisibilityPolicy`] and an opaque `observer_view`
/// identity (for example `(observer_id, policy_revision)`) from the
/// authenticated session and pass them into [`Self::baseline`], [`Self::poll`],
/// or [`Self::handle_request`].
///
/// Mixing `observer_view` with the requested [`SchemaWatchScope`] into each
/// [`WatchPosition::view`] token guarantees that a disconnected client whose
/// permissions narrowed or widened—or whose scope changed—cannot silently
/// resume a stale cursor, even when no store writes occurred while
/// disconnected.
///
/// `WatchHost` intentionally does not implement [`Clone`]: cloning a host
/// would create two independently mutable histories sharing the same `(epoch,
/// view_token)` cursor identity. Applications needing shared access across
/// tasks should wrap `WatchHost` in synchronization primitives; an intentional
/// independent fork must allocate a fresh `epoch`.
///
/// # Admission and `WireLimits`
///
/// Use [`Self::try_receive`] when accepting updates into a `WatchHost` with
/// finite [`WireLimits`]. Unlike the unchecked [`Self::receive`],
/// [`Self::try_receive`] validates incoming updates against
/// `max_changes_per_update`, the entry's resulting materialized
/// `max_facets_per_snapshot`, and `max_snapshots_per_baseline` before mutating
/// the store, ensuring no accepted update can leave state that subsequently
/// fails [`Self::baseline`] or [`Self::poll`]. Applications enforcing
/// transport-specific encoded byte-frame ceilings or per-room summary caps
/// should layer those additional admission checks above `try_receive`.
pub struct WatchHost<Sc>
where
    Sc: PresenceSchema,
{
    server: PresenceServer<Sc>,
    epoch: u64,
    clock_domain: ClockDomain,
    limits: WireLimits,
    view_hasher: DefaultHashBuilder,
}

impl<Sc> WatchHost<Sc>
where
    Sc: PresenceSchema,
{
    /// Creates an empty watch host with the given server instance `epoch`,
    /// `clock_domain`, and default [`WireLimits`].
    ///
    /// Applications should pick a fresh `epoch` on every server restart (for
    /// example, a random `u64` or persistent boot counter) so reconnecting
    /// clients never alias sequence numbers across restarts.
    #[must_use]
    pub fn new(epoch: u64, clock_domain: ClockDomain) -> Self {
        Self::from_server(PresenceServer::new(), epoch, clock_domain)
    }

    /// Wraps an existing [`PresenceServer`] with the given `epoch` and
    /// `clock_domain`.
    #[must_use]
    pub fn from_server(server: PresenceServer<Sc>, epoch: u64, clock_domain: ClockDomain) -> Self {
        Self {
            server,
            epoch,
            clock_domain,
            limits: WireLimits::default(),
            view_hasher: DefaultHashBuilder::default(),
        }
    }

    /// Configures whether future heartbeats advance the replicated sequence.
    /// [`ruthere::RefreshPolicy::Record`] sends ordinary v1 publications so
    /// replicas can display accurate ages. Expiry remains server-authoritative.
    /// The default coalesces refreshes without adding traffic.
    #[must_use]
    pub fn with_refresh_policy(mut self, policy: ruthere::RefreshPolicy) -> Self {
        self.server = self.server.with_refresh_policy(policy);
        self
    }

    /// Returns the active policy for liveness-only updates.
    /// See [`Self::with_refresh_policy`] to change it.
    #[must_use]
    pub const fn refresh_policy(&self) -> ruthere::RefreshPolicy {
        self.server.refresh_policy()
    }

    /// Configures the [`WireLimits`] enforced when producing baselines and
    /// chunking incremental delta batches.
    #[must_use]
    pub const fn with_limits(mut self, limits: WireLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Returns this host's restart epoch.
    #[must_use]
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Returns the clock domain advertised on baselines produced by this host.
    #[must_use]
    pub const fn clock_domain(&self) -> ClockDomain {
        self.clock_domain
    }

    /// Returns the active [`WireLimits`].
    #[must_use]
    pub const fn limits(&self) -> WireLimits {
        self.limits
    }

    /// Derives the server-issued [`ViewToken`] binding `(epoch, observer_view,
    /// scope)` for this host instance.
    ///
    /// Callers should pass an `observer_view` that uniquely identifies both
    /// the authenticated observer and its current visibility-policy revision
    /// (for example `(principal_id, grant_revision)`).
    #[must_use]
    pub fn view_token<V>(&self, observer_view: &V, scope: &SchemaWatchScope<Sc>) -> ViewToken
    where
        V: Hash + ?Sized,
    {
        let mut hasher = self.view_hasher.build_hasher();
        self.epoch.hash(&mut hasher);
        observer_view.hash(&mut hasher);
        scope.hash(&mut hasher);
        ViewToken::new(hasher.finish())
    }

    /// Returns the current authoritative `(epoch, view, last_sequence)`
    /// position for `(observer_view, scope)`.
    #[must_use]
    pub fn position_for<V>(&self, observer_view: &V, scope: &SchemaWatchScope<Sc>) -> WatchPosition
    where
        V: Hash + ?Sized,
    {
        WatchPosition::new(
            self.epoch,
            self.view_token(observer_view, scope),
            self.server.last_sequence(),
        )
    }

    /// Returns a read-only reference to the underlying [`PresenceServer`].
    #[must_use]
    pub const fn server(&self) -> &PresenceServer<Sc> {
        &self.server
    }

    /// Returns a mutable reference to the underlying [`PresenceServer`].
    #[must_use]
    pub const fn server_mut(&mut self) -> &mut PresenceServer<Sc> {
        &mut self.server
    }

    /// Consumes the host and returns the underlying [`PresenceServer`].
    #[must_use]
    pub fn into_server(self) -> PresenceServer<Sc> {
        self.server
    }

    /// Validates `update` structurally against this host's [`WireLimits`]
    /// (`max_changes_per_update`, the entry's resulting materialized
    /// `max_facets_per_snapshot`, and `max_snapshots_per_baseline`) before
    /// applying it to the underlying server.
    ///
    /// Prefer `try_receive` over [`Self::receive`] whenever `self.limits`
    /// imposes finite bounds so an accepted update can never leave the store
    /// in a state that fails subsequent [`Self::baseline`] or [`Self::poll`]
    /// calls. Returns `Err(WireError::LimitExceeded { .. })` without mutating
    /// store state when a structural limit would be violated.
    pub fn try_receive(&mut self, update: PresenceUpdate<Sc>) -> Result<PublishOutcome, WireError> {
        self.validate_incoming(&update)?;
        Ok(self.server.receive(update))
    }

    /// Receives one presence update directly into the underlying server
    /// without validating against [`Self::limits`].
    ///
    /// Prefer [`Self::try_receive`] unless you enforce your own admission
    /// checks (such as encoded byte-frame budgets alongside structural
    /// `WireLimits`) before calling `receive`.
    pub fn receive(&mut self, update: PresenceUpdate<Sc>) -> PublishOutcome {
        self.server.receive(update)
    }

    fn validate_incoming(&self, update: &PresenceUpdate<Sc>) -> Result<(), WireError> {
        self.limits.check(
            WireLimitKind::ChangesPerUpdate,
            update.changes.len(),
            self.limits.max_changes_per_update,
        )?;

        let key = PresenceEntryKey::from(update);
        if let Some(existing) = self.server.store().entry(&key) {
            if update.observed_at < existing.observed_at() {
                // Stale updates are ignored without mutating materialized state.
                return Ok(());
            }
            let mut kinds: HashSet<PresenceFacetKind<<Sc::Extension as ExtensionFacet>::Kind>> =
                HashSet::with_capacity(existing.facet_count().saturating_add(update.changes.len()));
            if existing.availability().is_some() {
                kinds.insert(PresenceFacetKind::Builtin(BuiltinFacetKind::Availability));
            }
            if existing.activity().is_some() {
                kinds.insert(PresenceFacetKind::Builtin(BuiltinFacetKind::Activity));
            }
            if existing.last_seen().is_some() {
                kinds.insert(PresenceFacetKind::Builtin(BuiltinFacetKind::LastSeen));
            }
            for facet in existing.extension_facets() {
                kinds.insert(PresenceFacetKind::Extension(facet.kind()));
            }
            for change in &update.changes {
                match change {
                    FacetChange::Set(facet) => {
                        kinds.insert(facet.kind());
                    }
                    FacetChange::Clear(kind) => {
                        kinds.remove(kind);
                    }
                }
            }
            self.limits.check(
                WireLimitKind::FacetsPerSnapshot,
                kinds.len(),
                self.limits.max_facets_per_snapshot,
            )?;
        } else {
            self.limits.check(
                WireLimitKind::SnapshotsPerBaseline,
                self.server.len().saturating_add(1),
                self.limits.max_snapshots_per_baseline,
            )?;
            let mut kinds: HashSet<PresenceFacetKind<<Sc::Extension as ExtensionFacet>::Kind>> =
                HashSet::with_capacity(update.changes.len());
            for change in &update.changes {
                match change {
                    FacetChange::Set(facet) => {
                        kinds.insert(facet.kind());
                    }
                    FacetChange::Clear(kind) => {
                        kinds.remove(kind);
                    }
                }
            }
            self.limits.check(
                WireLimitKind::FacetsPerSnapshot,
                kinds.len(),
                self.limits.max_facets_per_snapshot,
            )?;
        }

        Ok(())
    }

    /// Explicitly retracts one stored entry before expiry.
    pub fn retract(&mut self, key: &SchemaEntryKey<Sc>) -> Option<u64> {
        self.server.retract(key)
    }

    /// Explicitly retracts all stored entries matching `scope` in deterministic
    /// entry insertion order, returning how many entries were removed.
    pub fn retract_scope(&mut self, scope: &SchemaWatchScope<Sc>) -> usize {
        self.server.retract_scope(scope)
    }

    /// Explicitly retracts all stored entries asserted by `origin` in
    /// deterministic entry insertion order (`O(k log n)` via the secondary
    /// origin index), returning how many entries were removed.
    pub fn retract_origin(&mut self, origin: &Sc::Origin) -> usize {
        self.server.retract_origin(origin)
    }

    /// Explicitly retracts all stored entries whose `(address, origin)` key
    /// satisfies `predicate` in deterministic entry insertion order, returning
    /// how many entries were removed.
    pub fn retract_where<F>(&mut self, predicate: F) -> usize
    where
        F: FnMut(&SchemaEntryKey<Sc>) -> bool,
    {
        self.server.retract_where(predicate)
    }

    /// Expires entries whose deadline has elapsed by `now`.
    pub fn expire(&mut self, now: Timestamp) -> usize {
        self.server.expire(now)
    }

    /// Compacts retained changes with `sequence <= through`.
    pub fn compact_changes_through(&mut self, through: u64) -> usize {
        self.server.compact_changes_through(through)
    }

    /// Keeps at most the latest `keep` changes and returns the number removed.
    /// Call after delivery. This trims history once and preserves live entries.
    pub fn compact_to_latest(&mut self, keep: u64) -> usize {
        self.server.compact_to_latest(keep)
    }

    /// Discards current history and returns the number removed. Existing
    /// cursors behind the sequence tail will need a new baseline.
    pub fn discard_changes(&mut self) -> usize {
        self.server.discard_changes()
    }

    /// Returns the earliest finite expiry deadline among stored entries, if
    /// any.
    #[must_use]
    pub fn next_expiry(&self) -> Option<Timestamp> {
        self.server.next_expiry()
    }

    /// Returns point-in-time diagnostic gauges and lifecycle counters.
    #[must_use]
    pub fn stats(&self) -> StoreStats {
        self.server.stats()
    }

    /// Atomically captures a visible baseline for `(scope, observer_view,
    /// visibility)` paired with the server's consistent [`WatchPosition`] and
    /// echoed client subscription `generation`.
    ///
    /// Validates both outer (`max_snapshots_per_baseline`) and nested
    /// (`max_facets_per_snapshot`) [`WireLimits`] before returning so the host
    /// never produces a baseline that a replica with identical limits would
    /// reject. Callers that want elapsed leases removed before baseline
    /// capture should run [`Self::expire`] with their server clock first.
    ///
    /// Only visible entries count toward the limits. Construction stops at the
    /// first excess entry, so a baseline count error reports the number seen
    /// up to that point, which may be smaller than the full visible population.
    pub fn baseline<V, P>(
        &self,
        generation: u64,
        scope: &SchemaWatchScope<Sc>,
        observer_view: &V,
        visibility: &P,
    ) -> Result<WireBaseline<Sc>, WireError>
    where
        V: Hash + ?Sized,
        P: VisibilityPolicy<Sc>,
    {
        let position = self.position_for(observer_view, scope);
        let mut snapshots = Vec::new();
        for entry in self
            .server
            .store()
            .entries_in_scope_visible(scope, visibility)
        {
            self.limits.check(
                WireLimitKind::SnapshotsPerBaseline,
                snapshots.len() + 1,
                self.limits.max_snapshots_per_baseline,
            )?;
            self.limits.check(
                WireLimitKind::FacetsPerSnapshot,
                entry.facet_count(),
                self.limits.max_facets_per_snapshot,
            )?;
            snapshots.push(WireSnapshot::from_entry(entry));
        }
        let baseline = WireBaseline::new(generation, position, self.clock_domain, snapshots);
        // Preserve duplicate-key and duplicate-facet checks for outbound data.
        baseline.validate(&self.limits)?;
        Ok(baseline)
    }

    /// Polls up to `limits.max_changes_per_batch` visible incremental changes
    /// matching `(scope, observer_view, visibility)` beyond `position`,
    /// returning either a validated [`WireDeltaBatch`] or
    /// [`WireWatchEvent::ResyncRequired`].
    ///
    /// Callers should drive [`Self::expire`] on the server clock so elapsed
    /// leases emit server-authoritative `Expired` changes into the retained
    /// log.
    ///
    /// - If `position.epoch != self.epoch`, returns `ResyncReason::EpochMismatch`.
    /// - If `position.view != expected_view`, returns `ResyncReason::ScopeOrPolicyChanged`.
    /// - If `position.sequence > last_sequence` or retained history was
    ///   compacted past `position.sequence`, returns `ResyncReason::RetainedGap`.
    /// - Uses bounded store traversal so multi-batch catch-up stays linear
    ///   (`O(N)`) in the number of retained changes rather than quadratic.
    /// - Enforces both outer and nested [`WireLimits`] (`max_changes_per_batch`,
    ///   `max_changes_per_update`, `max_facets_per_snapshot`) before returning,
    ///   ensuring the host never emits an outbound delta that violates its own
    ///   limits.
    pub fn poll<V, P>(
        &self,
        generation: u64,
        scope: &SchemaWatchScope<Sc>,
        observer_view: &V,
        visibility: &P,
        position: WatchPosition,
    ) -> Result<WireWatchEvent<Sc>, WireError>
    where
        V: Hash + ?Sized,
        P: VisibilityPolicy<Sc>,
    {
        let current_position = self.position_for(observer_view, scope);
        if position.epoch != self.epoch {
            return Ok(WireWatchEvent::ResyncRequired {
                generation,
                reason: ResyncReason::EpochMismatch {
                    requested_epoch: position.epoch,
                    current_epoch: self.epoch,
                },
                current_position,
            });
        }

        if position.view != current_position.view {
            return Ok(WireWatchEvent::ResyncRequired {
                generation,
                reason: ResyncReason::ScopeOrPolicyChanged,
                current_position,
            });
        }

        if position.sequence > current_position.sequence {
            return Ok(WireWatchEvent::ResyncRequired {
                generation,
                reason: ResyncReason::RetainedGap {
                    requested_since: position.sequence,
                    retained_floor: self.server.retained_floor_sequence(),
                    last_sequence: current_position.sequence,
                },
                current_position,
            });
        }

        let max_batch = self.limits.max_changes_per_batch;
        match self.server.store().changes_since_visible_scoped_bounded(
            position.sequence,
            scope,
            visibility,
            max_batch,
        ) {
            Err(gap) => Ok(WireWatchEvent::ResyncRequired {
                generation,
                reason: ResyncReason::from(gap),
                current_position,
            }),
            Ok((changes, scanned_seq)) => {
                if max_batch == 0 && scanned_seq < current_position.sequence {
                    return Ok(WireWatchEvent::ResyncRequired {
                        generation,
                        reason: ResyncReason::SlowConsumer,
                        current_position,
                    });
                }

                let to = WatchPosition::new(self.epoch, current_position.view, scanned_seq);
                let batch = WireDeltaBatch::from_canonical(generation, position, to, &changes);
                batch.validate(&self.limits)?;
                Ok(WireWatchEvent::Delta(batch))
            }
        }
    }

    /// Polls a push subscription, suppressing empty filtered deltas.
    ///
    /// Pass the same scope and observer view as for [`Self::poll`]. Each call
    /// checks the epoch, view and retained history even when no event is sent.
    /// `Ok(None)` means the scan reached the tail without a visible change.
    /// For a bounded batch, keep polling until the cursor reaches the tail
    /// before discarding the remaining history.
    ///
    /// Returning a delta advances `cursor` for the next delivery. Queue it in
    /// order or discard the cursor if delivery fails. A resync event or error
    /// leaves the cursor unchanged. After resync start a fresh cursor with
    /// the replacement baseline. Use [`Self::poll`] for request/response
    /// protocols that require a reply even when nothing changed.
    pub fn poll_changed<V, P>(
        &self,
        cursor: &mut WatchDeliveryCursor,
        scope: &SchemaWatchScope<Sc>,
        observer_view: &V,
        visibility: &P,
    ) -> Result<Option<WireWatchEvent<Sc>>, WireError>
    where
        V: Hash + ?Sized,
        P: VisibilityPolicy<Sc>,
    {
        let mut event = self.poll(
            cursor.generation,
            scope,
            observer_view,
            visibility,
            cursor.scanned_position(),
        )?;
        if let WireWatchEvent::Delta(batch) = &mut event {
            cursor.scanned_sequence = batch.to.sequence;
            if batch.changes.is_empty() {
                return Ok(None);
            }
            // Only successful empty polls separate emitted from scanned.
            // Extending the lower bound preserves the validated change order.
            batch.from = cursor.emitted;
            cursor.emitted = batch.to;
        }
        Ok(Some(event))
    }

    /// Handles a client [`WireWatchRequest`] under the server-derived
    /// `(observer_view, visibility)` session binding.
    pub fn handle_request<V, P>(
        &self,
        request: &WireWatchRequest<Sc>,
        observer_view: &V,
        visibility: &P,
    ) -> Result<WireWatchEvent<Sc>, WireError>
    where
        V: Hash + ?Sized,
        P: VisibilityPolicy<Sc>,
    {
        match request {
            WireWatchRequest::Subscribe { generation, scope } => {
                let canonical_scope = WatchScope::from(scope.clone());
                self.baseline(*generation, &canonical_scope, observer_view, visibility)
                    .map(WireWatchEvent::Baseline)
            }
            WireWatchRequest::Resume {
                generation,
                scope,
                position,
            } => {
                let canonical_scope = WatchScope::from(scope.clone());
                self.poll(
                    *generation,
                    &canonical_scope,
                    observer_view,
                    visibility,
                    *position,
                )
            }
        }
    }

    /// Produces a [`WireWatchEvent::ResyncRequired`] event instructing an
    /// active watcher on `generation` to rebuild its baseline because its
    /// authorization or watch scope changed.
    #[must_use]
    pub fn invalidate_session<V>(
        &self,
        generation: u64,
        scope: &SchemaWatchScope<Sc>,
        observer_view: &V,
    ) -> WireWatchEvent<Sc>
    where
        V: Hash + ?Sized,
    {
        WireWatchEvent::ResyncRequired {
            generation,
            reason: ResyncReason::ScopeOrPolicyChanged,
            current_position: self.position_for(observer_view, scope),
        }
    }
}

impl<Sc> Debug for WatchHost<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WatchHost")
            .field("server", &self.server)
            .field("epoch", &self.epoch)
            .field("clock_domain", &self.clock_domain)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}
