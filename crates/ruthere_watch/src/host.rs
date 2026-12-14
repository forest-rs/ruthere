// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use core::fmt::{self, Debug};
use core::hash::{BuildHasher, Hash, Hasher};

use hashbrown::DefaultHashBuilder;
use ruthere_core::{PresenceSchema, PresenceUpdate, Timestamp};
use ruthere_server::{
    PresenceServer, PublishOutcome, SchemaEntryKey, SchemaWatchScope, StoreStats, VisibilityPolicy,
    WatchScope,
};
use ruthere_wire::v1::{
    ResyncReason, ViewToken, WatchPosition, WireBaseline, WireDeltaBatch, WireWatchEvent,
    WireWatchRequest,
};
use ruthere_wire::{ClockDomain, WireError, WireLimits};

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

    /// Receives one presence update into the underlying server.
    pub fn receive(&mut self, update: PresenceUpdate<Sc>) -> PublishOutcome {
        self.server.receive(update)
    }

    /// Explicitly retracts one stored entry before expiry.
    pub fn retract(&mut self, key: &SchemaEntryKey<Sc>) -> Option<u64> {
        self.server.retract(key)
    }

    /// Expires entries whose deadline has elapsed by `now`.
    pub fn expire(&mut self, now: Timestamp) -> usize {
        self.server.expire(now)
    }

    /// Compacts retained changes with `sequence <= through`.
    pub fn compact_changes_through(&mut self, through: u64) -> usize {
        self.server.compact_changes_through(through)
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
        let snapshots = self
            .server
            .store()
            .snapshots_in_scope_visible(scope, visibility);
        let baseline =
            WireBaseline::from_canonical(generation, position, self.clock_domain, &snapshots);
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
