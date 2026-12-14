// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! WebTransport presence server wrapping [`ruthere_wire::watch::WatchHost`]
//! and per-subscriber [`ruthere_wire::watch::BoundedWatchQueue`]s.
//!
//! All authentication, session capability checks, observation timestamps,
//! lease durations, and visibility policy revisions are owned here at the
//! application/server layer rather than inside `ruthere`.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ruthere::{
    Activity, Availability, Expiry, PresenceAddress, PresenceEntryKey, PresenceUpdate,
    PublishOutcome, SchemaEntryKey, SchemaWatchScope, StoreChangeKind, Timestamp, Visibility,
    WatchScope,
};
use ruthere_wire::v1::{
    ResyncReason, WatchPosition, WireSubjectSummary, WireWatchEvent, WireWatchRequest,
};
use ruthere_wire::watch::{BoundedWatchQueue, QueuePushOutcome, WatchHost};
use ruthere_wire::{ClockDomain, WireError, WireLimits};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use wtransport::tls::Sha256Digest;
use wtransport::{Connection, Endpoint, Identity, ServerConfig};

use crate::admission::AdmissionTracker;

use crate::protocol::{
    AuthRequest, AuthResponse, FacetPatch, MAX_FRAME_BYTES, ProtocolError, PublishReceiptOutcome,
    PublishRequest, RetractRequest, RpcErrorCode, RpcResponse, StreamKind, encoded_envelope_len,
    read_envelope, write_envelope,
};
use crate::schema::{
    NetSchema, ObserverViewKey, PrincipalId, RoomId, RoomVisibility, RoomVisibilityPolicy,
    SessionGrant, StatusFacet, StatusFacetKind,
};

/// Monotonic server clock supporting deterministic tests and walkthroughs.
///
/// Guards against backward jumps with an atomic maximum update so observation
/// timestamps never regress.
#[derive(Debug)]
pub(crate) struct ManualClock {
    now: AtomicU64,
}

impl ManualClock {
    /// Creates a new clock initialized at `initial`.
    #[must_use]
    pub(crate) const fn new(initial: u64) -> Self {
        Self {
            now: AtomicU64::new(initial),
        }
    }

    /// Returns the current server [`Timestamp`].
    #[must_use]
    pub(crate) fn now(&self) -> Timestamp {
        Timestamp::new(self.now.load(Ordering::SeqCst))
    }

    /// Advances the clock to at least `target` (never moving backward).
    pub(crate) fn advance_to(&self, target: u64) -> Timestamp {
        let prev = self.now.fetch_max(target, Ordering::SeqCst);
        Timestamp::new(prev.max(target))
    }

    /// Advances the clock forward by `delta`.
    pub(crate) fn advance_by(&self, delta: u64) -> Timestamp {
        let mut current = self.now.load(Ordering::SeqCst);
        loop {
            let next = current.saturating_add(delta);
            match self
                .now
                .compare_exchange(current, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return Timestamp::new(next),
                Err(actual) => current = actual,
            }
        }
    }
}

/// Configuration for [`PresenceHub`] and [`NetworkedPresenceServer`].
#[derive(Clone, Debug)]
pub(crate) struct PresenceServerOptions {
    /// Authoritative restart epoch advertised in [`ruthere_wire::v1::WatchPosition`].
    pub(crate) epoch: u64,
    /// Server-enforced presence lease duration in clock units.
    pub(crate) lease_duration: u64,
    /// Clock domain advertised on watch baselines.
    pub(crate) clock_domain: ClockDomain,
    /// Wire validation and delta batching limits enforced by [`WatchHost`].
    pub(crate) wire_limits: WireLimits,
    /// Maximum number of queued [`WireWatchEvent`]s per connected watcher
    /// before triggering [`ruthere_wire::v1::ResyncReason::SlowConsumer`].
    pub(crate) watch_queue_capacity: usize,
    /// Maximum encoded frame size in bytes enforced before allocation.
    pub(crate) max_frame_bytes: usize,
}

impl Default for PresenceServerOptions {
    fn default() -> Self {
        Self {
            epoch: 1,
            lease_duration: 60_000,
            clock_domain: ClockDomain::MonotonicMillis,
            wire_limits: WireLimits::default(),
            watch_queue_capacity: 16,
            max_frame_bytes: MAX_FRAME_BYTES,
        }
    }
}

struct SubscriberState {
    principal: PrincipalId,
    observer_view: ObserverViewKey,
    policy: RoomVisibilityPolicy,
    scope: SchemaWatchScope<NetSchema>,
    generation: u64,
    has_seen_request: bool,
    cursor: WatchPosition,
    active: bool,
    queue: BoundedWatchQueue<NetSchema>,
    notify: Arc<Notify>,
}

struct HubInner {
    host: WatchHost<NetSchema>,
    admission: AdmissionTracker,
    tokens: BTreeMap<String, PrincipalId>,
    grants: BTreeMap<PrincipalId, SessionGrant>,
    next_session_id: u64,
    next_subscriber_id: u64,
    subscribers: BTreeMap<u64, SubscriberState>,
}

/// Serialized presence state owner coordinating [`WatchHost`], authorization
/// grants, server-side lease expiry, and per-watcher [`BoundedWatchQueue`]s.
pub(crate) struct PresenceHub {
    options: PresenceServerOptions,
    clock: Arc<ManualClock>,
    inner: Mutex<HubInner>,
}

impl std::fmt::Debug for PresenceHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PresenceHub")
            .field("options", &self.options)
            .field("clock", &self.clock)
            .finish_non_exhaustive()
    }
}

impl PresenceHub {
    /// Creates a new presence hub backed by `clock` and `options`.
    #[must_use]
    pub(crate) fn new(clock: Arc<ManualClock>, options: PresenceServerOptions) -> Self {
        let host =
            WatchHost::new(options.epoch, options.clock_domain).with_limits(options.wire_limits);
        let admission = AdmissionTracker::new(
            options.clock_domain,
            options.wire_limits,
            options.max_frame_bytes,
        );
        Self {
            options,
            clock,
            inner: Mutex::new(HubInner {
                host,
                admission,
                tokens: BTreeMap::new(),
                grants: BTreeMap::new(),
                next_session_id: 1,
                next_subscriber_id: 1,
                subscribers: BTreeMap::new(),
            }),
        }
    }

    /// Returns the active server options.
    #[must_use]
    pub(crate) const fn options(&self) -> &PresenceServerOptions {
        &self.options
    }

    /// Registers a bearer `token` bound to `grant`.
    pub(crate) fn register_token(&self, token: impl Into<String>, grant: SessionGrant) {
        let mut inner = self.inner.lock().expect("hub mutex poisoned");
        let principal = grant.principal.clone();
        inner.tokens.insert(token.into(), principal.clone());
        inner.grants.insert(principal, grant);
    }

    /// Mutates the authorization grant for `principal`, increments its
    /// `policy_revision`, and invalidates all active watch streams belonging
    /// to that principal with `ScopeOrPolicyChanged`.
    ///
    /// Disconnected watchers for `principal` will observe the changed
    /// [`ruthere_wire::v1::ViewToken`] on their next `Resume` and automatically
    /// receive `ResyncRequired(ScopeOrPolicyChanged)`.
    pub(crate) fn update_grant<F>(&self, principal: &PrincipalId, mutate: F) -> bool
    where
        F: FnOnce(&mut SessionGrant),
    {
        let mut inner = self.inner.lock().expect("hub mutex poisoned");
        let Some(grant) = inner.grants.get_mut(principal) else {
            return false;
        };
        mutate(grant);
        grant.policy_revision = grant.policy_revision.saturating_add(1);
        let new_view = grant.observer_view();
        let new_policy = grant.visibility_policy();

        let HubInner {
            host, subscribers, ..
        } = &mut *inner;

        for sub in subscribers.values_mut() {
            if &sub.principal != principal {
                continue;
            }
            sub.observer_view = new_view.clone();
            sub.policy = new_policy.clone();
            if sub.active {
                let event = host.invalidate_session(sub.generation, &sub.scope, &sub.observer_view);
                sub.active = false;
                let _ = sub.queue.push(event);
                sub.notify.notify_one();
            }
        }
        true
    }

    /// Expires all entries whose server lease deadline has elapsed at the
    /// current server clock and fans out server-authoritative `Expired` deltas
    /// to active watchers.
    pub(crate) fn expire_now(&self) -> usize {
        let mut inner = self.inner.lock().expect("hub mutex poisoned");
        let now = self.clock.now();
        let expired = expire_and_sync_admission_locked(&mut inner, now);
        if expired > 0 {
            fanout_deltas_locked(&mut inner, self.options.max_frame_bytes);
        }
        expired
    }

    /// Compacts retained store changes with `sequence <= through`.
    pub(crate) fn compact_changes_through(&self, through: u64) -> usize {
        let mut inner = self.inner.lock().expect("hub mutex poisoned");
        inner.host.compact_changes_through(through)
    }

    /// Returns the store's latest recorded change sequence.
    #[must_use]
    pub(crate) fn last_sequence(&self) -> u64 {
        let inner = self.inner.lock().expect("hub mutex poisoned");
        inner.host.server().last_sequence()
    }

    /// Returns the store's retained floor sequence.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn retained_floor_sequence(&self) -> u64 {
        let inner = self.inner.lock().expect("hub mutex poisoned");
        inner.host.server().retained_floor_sequence()
    }

    /// Returns the number of live entries currently stored on the server.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn live_entry_count(&self) -> usize {
        let inner = self.inner.lock().expect("hub mutex poisoned");
        inner.host.stats().active_entries
    }

    /// Returns cumulative dropped events across all currently registered
    /// watcher queues.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn total_dropped_watch_events(&self) -> u64 {
        let inner = self.inner.lock().expect("hub mutex poisoned");
        inner
            .subscribers
            .values()
            .map(|sub| sub.queue.dropped_events())
            .sum()
    }

    /// Returns the number of currently registered watch stream subscribers.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn subscriber_count(&self) -> usize {
        let inner = self.inner.lock().expect("hub mutex poisoned");
        inner.subscribers.len()
    }

    /// Handles a publication at an explicit observation timestamp (used in
    /// tests to verify explicit `IgnoredStale` receipts).
    #[cfg(test)]
    pub(crate) fn handle_publish_at(
        &self,
        principal: &PrincipalId,
        req: PublishRequest,
        observed_at: Timestamp,
    ) -> RpcResponse {
        let mut inner = self.inner.lock().expect("hub mutex poisoned");
        self.handle_publish_locked(&mut inner, principal, req, observed_at)
    }

    /// Authenticates a bearer token and allocates a server session identifier.
    fn authenticate(&self, token: &str) -> AuthResponse {
        let mut inner = self.inner.lock().expect("hub mutex poisoned");
        let Some(principal) = inner.tokens.get(token).cloned() else {
            return AuthResponse::Rejected {
                reason: "unknown or revoked session token".to_owned(),
            };
        };
        if !inner.grants.contains_key(&principal) {
            return AuthResponse::Rejected {
                reason: "principal has no active authorization grant".to_owned(),
            };
        }
        let session_id = inner.next_session_id;
        inner.next_session_id = inner.next_session_id.saturating_add(1);
        AuthResponse::Accepted {
            principal,
            session_id,
            server_epoch: self.options.epoch,
            clock_domain: self.options.clock_domain,
        }
    }

    /// Handles a session-bound [`PublishRequest`].
    ///
    /// Identity (`subject`, `origin`), timestamp (`observed_at`), and lease
    /// expiry are derived exclusively from the authenticated session and
    /// authoritative server clock sampled inside the hub lock.
    ///
    /// Before mutating the live store, bounded admission verifies that the
    /// resulting materialized snapshot, full-store baseline, single-change
    /// delta, and room roster all remain within `WireLimits` and
    /// `max_frame_bytes`.
    pub(crate) fn handle_publish(
        &self,
        principal: &PrincipalId,
        req: PublishRequest,
    ) -> RpcResponse {
        let mut inner = self.inner.lock().expect("hub mutex poisoned");
        let now = self.clock.now();
        self.handle_publish_locked(&mut inner, principal, req, now)
    }

    fn handle_publish_locked(
        &self,
        inner: &mut HubInner,
        principal: &PrincipalId,
        req: PublishRequest,
        now: Timestamp,
    ) -> RpcResponse {
        let max_frame_bytes = self.options.max_frame_bytes;
        let expired = expire_and_sync_admission_locked(inner, now);

        let Some(grant) = inner.grants.get(principal).cloned() else {
            if expired > 0 {
                fanout_deltas_locked(inner, max_frame_bytes);
            }
            return RpcResponse::Error {
                code: RpcErrorCode::Unauthorized,
                message: "session grant no longer exists".to_owned(),
            };
        };

        if !grant.capabilities.publish {
            if expired > 0 {
                fanout_deltas_locked(inner, max_frame_bytes);
            }
            return RpcResponse::Error {
                code: RpcErrorCode::Forbidden,
                message: format!("principal `{principal}` lacks publish capability"),
            };
        }

        if !grant.publishable_rooms.contains(&req.room) {
            if expired > 0 {
                fanout_deltas_locked(inner, max_frame_bytes);
            }
            return RpcResponse::Error {
                code: RpcErrorCode::Forbidden,
                message: format!(
                    "principal `{principal}` is not authorized to publish in room `{}`",
                    req.room
                ),
            };
        }

        let visibility: Visibility<RoomVisibility> = req.visibility.into();
        if let Visibility::Restricted(RoomVisibility::TeamOnly(ref target_room)) = visibility
            && (target_room != &req.room || !grant.team_rooms.contains(target_room))
        {
            if expired > 0 {
                fanout_deltas_locked(inner, max_frame_bytes);
            }
            return RpcResponse::Error {
                code: RpcErrorCode::Forbidden,
                message: format!(
                    "principal `{principal}` cannot publish TeamOnly visibility for `{target_room}` in room `{}`",
                    req.room
                ),
            };
        }

        let expires_at = now.get().saturating_add(self.options.lease_duration);
        let address = PresenceAddress::new(principal.clone(), req.room, Some(req.resource));
        let entry_key = PresenceEntryKey::new(address.clone(), principal.clone());
        let mut update = PresenceUpdate::<NetSchema>::new(
            address,
            principal.clone(),
            visibility,
            now,
            Expiry::At(Timestamp::new(expires_at)),
        );

        match req.activity {
            FacetPatch::Keep => {}
            FacetPatch::Set(wire_activity) => {
                let activity: Activity = wire_activity.into();
                update = update.set_activity(activity);
            }
            FacetPatch::Clear => {
                update = update.clear_activity();
            }
        }

        match req.availability {
            FacetPatch::Keep => {}
            FacetPatch::Set(wire_availability) => {
                let availability: Availability = wire_availability.into();
                update = update.set_availability(availability);
            }
            FacetPatch::Clear => {
                update = update.clear_availability();
            }
        }

        match req.focus {
            FacetPatch::Keep => {}
            FacetPatch::Set(text) => {
                update = update.set_extension(StatusFacet::Focus(text));
            }
            FacetPatch::Clear => {
                update = update.clear_extension(StatusFacetKind::Focus);
            }
        }

        // Incremental bounded admission: verify structural WireLimits (including
        // `max_facets_per_snapshot`, `max_snapshots_per_summary`, and
        // `max_snapshots_per_baseline`) plus dominance-invariant worst-case
        // frame budgets before mutating the live store.
        let existing = inner.host.server().store().snapshot(&entry_key);
        let plan = match inner
            .admission
            .check_publish(&entry_key, existing.as_ref(), &update)
        {
            Ok(plan) => plan,
            Err(message) => {
                if expired > 0 {
                    fanout_deltas_locked(inner, max_frame_bytes);
                }
                return RpcResponse::Error {
                    code: RpcErrorCode::LimitExceeded,
                    message,
                };
            }
        };

        let outcome = inner.host.receive(update);
        let (receipt_outcome, applied_expiry, sequence) = match outcome {
            PublishOutcome::Recorded(sequence) => {
                inner.admission.commit_publish(plan);
                (
                    PublishReceiptOutcome::Recorded,
                    Some(expires_at),
                    Some(sequence),
                )
            }
            PublishOutcome::Refreshed => {
                inner.admission.commit_publish(plan);
                (PublishReceiptOutcome::Refreshed, Some(expires_at), None)
            }
            PublishOutcome::IgnoredStale => (PublishReceiptOutcome::IgnoredStale, None, None),
        };

        if receipt_outcome == PublishReceiptOutcome::Recorded || expired > 0 {
            fanout_deltas_locked(inner, max_frame_bytes);
        }

        RpcResponse::Published {
            observed_at: now.get(),
            expires_at: applied_expiry,
            outcome: receipt_outcome,
            sequence,
        }
    }

    /// Handles a session-bound [`RetractRequest`] for the authenticated
    /// principal's own resource.
    pub(crate) fn handle_retract(
        &self,
        principal: &PrincipalId,
        req: RetractRequest,
    ) -> RpcResponse {
        let mut inner = self.inner.lock().expect("hub mutex poisoned");
        let now = self.clock.now();
        let max_frame_bytes = self.options.max_frame_bytes;
        let expired = expire_and_sync_admission_locked(&mut inner, now);

        let Some(grant) = inner.grants.get(principal).cloned() else {
            if expired > 0 {
                fanout_deltas_locked(&mut inner, max_frame_bytes);
            }
            return RpcResponse::Error {
                code: RpcErrorCode::Unauthorized,
                message: "session grant no longer exists".to_owned(),
            };
        };

        if !grant.capabilities.publish || !grant.publishable_rooms.contains(&req.room) {
            if expired > 0 {
                fanout_deltas_locked(&mut inner, max_frame_bytes);
            }
            return RpcResponse::Error {
                code: RpcErrorCode::Forbidden,
                message: format!(
                    "principal `{principal}` is not authorized to retract presence in room `{}`",
                    req.room
                ),
            };
        }

        let key: SchemaEntryKey<NetSchema> = PresenceEntryKey::new(
            PresenceAddress::new(principal.clone(), req.room, Some(req.resource)),
            principal.clone(),
        );
        let sequence = inner.host.retract(&key);
        if sequence.is_some() {
            inner.admission.remove(&key);
        }

        if sequence.is_some() || expired > 0 {
            fanout_deltas_locked(&mut inner, max_frame_bytes);
        }

        RpcResponse::Retracted { sequence }
    }

    /// Handles a snapshot-oriented server-authoritative roster query for `room`.
    pub(crate) fn handle_observe_roster(
        &self,
        principal: &PrincipalId,
        room: &RoomId,
    ) -> RpcResponse {
        let mut inner = self.inner.lock().expect("hub mutex poisoned");
        let now = self.clock.now();
        let max_frame_bytes = self.options.max_frame_bytes;
        let expired = expire_and_sync_admission_locked(&mut inner, now);
        if expired > 0 {
            fanout_deltas_locked(&mut inner, max_frame_bytes);
        }

        let Some(grant) = inner.grants.get(principal).cloned() else {
            return RpcResponse::Error {
                code: RpcErrorCode::Unauthorized,
                message: "session grant no longer exists".to_owned(),
            };
        };

        if !grant.capabilities.observe || !grant.observable_rooms.contains(room) {
            return RpcResponse::Error {
                code: RpcErrorCode::Forbidden,
                message: format!(
                    "principal `{principal}` is not authorized to observe room `{room}`"
                ),
            };
        }

        let policy = grant.visibility_policy();
        let summaries = inner
            .host
            .server()
            .store()
            .subject_summaries_in_context_visible(room, &policy);
        let entries = summaries
            .iter()
            .map(WireSubjectSummary::from_canonical)
            .collect();

        RpcResponse::Roster {
            observed_at: now.get(),
            entries,
        }
    }

    fn register_subscriber(&self, principal: &PrincipalId) -> Option<(u64, Arc<Notify>)> {
        let mut inner = self.inner.lock().expect("hub mutex poisoned");
        let grant = inner.grants.get(principal)?.clone();
        if !grant.capabilities.observe {
            return None;
        }
        let sub_id = inner.next_subscriber_id;
        inner.next_subscriber_id = inner.next_subscriber_id.saturating_add(1);
        let notify = Arc::new(Notify::new());
        let observer_view = grant.observer_view();
        let scope = WatchScope::All;
        let cursor = inner.host.position_for(&observer_view, &scope);
        inner.subscribers.insert(
            sub_id,
            SubscriberState {
                principal: principal.clone(),
                observer_view,
                policy: grant.visibility_policy(),
                scope,
                generation: 0,
                has_seen_request: false,
                cursor,
                active: false,
                queue: BoundedWatchQueue::new(self.options.watch_queue_capacity),
                notify: Arc::clone(&notify),
            },
        );
        Some((sub_id, notify))
    }

    fn unregister_subscriber(&self, sub_id: u64) {
        let mut inner = self.inner.lock().expect("hub mutex poisoned");
        inner.subscribers.remove(&sub_id);
    }

    fn handle_watch_request(
        &self,
        sub_id: u64,
        principal: &PrincipalId,
        request: &WireWatchRequest<NetSchema>,
    ) -> Result<bool, WireError> {
        let mut inner = self.inner.lock().expect("hub mutex poisoned");
        let now = self.clock.now();
        let max_frame_bytes = self.options.max_frame_bytes;
        let expired = expire_and_sync_admission_locked(&mut inner, now);
        if expired > 0 {
            fanout_deltas_locked(&mut inner, max_frame_bytes);
        }

        let Some(grant) = inner.grants.get(principal).cloned() else {
            return Ok(false);
        };
        if !grant.capabilities.observe {
            return Ok(false);
        }

        let observer_view = grant.observer_view();
        let policy = grant.visibility_policy();

        let HubInner {
            host, subscribers, ..
        } = &mut *inner;
        let Some(sub) = subscribers.get_mut(&sub_id) else {
            return Ok(false);
        };

        let generation = request.generation();
        if sub.has_seen_request && generation <= sub.generation {
            return Ok(true);
        }

        let canonical_scope: SchemaWatchScope<NetSchema> = match request {
            WireWatchRequest::Subscribe { scope, .. } | WireWatchRequest::Resume { scope, .. } => {
                WatchScope::from(scope.clone())
            }
        };

        let event = host.handle_request(request, &observer_view, &policy)?;

        sub.generation = generation;
        sub.has_seen_request = true;
        sub.observer_view = observer_view;
        sub.policy = policy;
        sub.scope = canonical_scope;

        match event {
            WireWatchEvent::Baseline(baseline) => {
                sub.cursor = baseline.position;
                sub.active = true;
                let outcome = sub.queue.push(WireWatchEvent::Baseline(baseline));
                if outcome == QueuePushOutcome::Overflowed {
                    sub.active = false;
                }
            }
            WireWatchEvent::Delta(batch) => {
                let delta_event = WireWatchEvent::Delta(batch);
                if matches!(encoded_envelope_len(&delta_event), Ok(len) if len <= max_frame_bytes) {
                    if let WireWatchEvent::Delta(ref b) = delta_event {
                        sub.cursor = b.to;
                    }
                    sub.active = true;
                    let outcome = sub.queue.push(delta_event);
                    if outcome == QueuePushOutcome::Overflowed {
                        sub.active = false;
                    } else {
                        drain_subscriber_deltas_locked(host, sub, max_frame_bytes);
                    }
                } else {
                    // Multi-change catch-up batch exceeded max_frame_bytes;
                    // fall back cleanly to SlowConsumer so the watcher rebuilds
                    // from a guaranteed-representable baseline.
                    let resync = WireWatchEvent::ResyncRequired {
                        generation: sub.generation,
                        reason: ResyncReason::SlowConsumer,
                        current_position: host.position_for(&sub.observer_view, &sub.scope),
                    };
                    sub.active = false;
                    let _ = sub.queue.push(resync);
                }
            }
            resync @ WireWatchEvent::ResyncRequired { .. } => {
                sub.active = false;
                let _ = sub.queue.push(resync);
            }
        }

        sub.notify.notify_one();
        Ok(true)
    }

    fn pop_subscriber_event(&self, sub_id: u64) -> Option<WireWatchEvent<NetSchema>> {
        let mut inner = self.inner.lock().expect("hub mutex poisoned");
        let sub = inner.subscribers.get_mut(&sub_id)?;
        sub.queue.pop()
    }
}

/// Runs `host.expire(now)` and removes every expired entry from
/// `inner.admission` in O(expired) time.
fn expire_and_sync_admission_locked(inner: &mut HubInner, now: Timestamp) -> usize {
    let seq_before = inner.host.server().last_sequence();
    let expired = inner.host.expire(now);
    if expired > 0
        && let Ok(changes) = inner.host.server().store().changes_since(seq_before)
    {
        for change in changes {
            if let StoreChangeKind::Expired(exp) = change.kind {
                inner.admission.remove(&exp.key);
            }
        }
    }
    expired
}

fn fanout_deltas_locked(inner: &mut HubInner, max_frame_bytes: usize) {
    let HubInner {
        host, subscribers, ..
    } = inner;
    for sub in subscribers.values_mut() {
        if !sub.active || sub.queue.is_overflowed() {
            continue;
        }
        drain_subscriber_deltas_locked(host, sub, max_frame_bytes);
    }
}

fn drain_subscriber_deltas_locked(
    host: &WatchHost<NetSchema>,
    sub: &mut SubscriberState,
    max_frame_bytes: usize,
) {
    let target_seq = host.server().last_sequence();
    while sub.active && !sub.queue.is_overflowed() && sub.cursor.sequence < target_seq {
        match host.poll(
            sub.generation,
            &sub.scope,
            &sub.observer_view,
            &sub.policy,
            sub.cursor,
        ) {
            Ok(WireWatchEvent::Delta(batch)) => {
                if batch.to.sequence == sub.cursor.sequence {
                    break;
                }
                let next_cursor = batch.to;
                let event = WireWatchEvent::Delta(batch);
                if !matches!(encoded_envelope_len(&event), Ok(len) if len <= max_frame_bytes) {
                    let resync = WireWatchEvent::ResyncRequired {
                        generation: sub.generation,
                        reason: ResyncReason::SlowConsumer,
                        current_position: host.position_for(&sub.observer_view, &sub.scope),
                    };
                    sub.active = false;
                    let _ = sub.queue.push(resync);
                    sub.notify.notify_one();
                    break;
                }
                sub.cursor = next_cursor;
                let outcome = sub.queue.push(event);
                sub.notify.notify_one();
                if outcome == QueuePushOutcome::Overflowed {
                    sub.active = false;
                    break;
                }
            }
            Ok(resync @ WireWatchEvent::ResyncRequired { .. }) => {
                sub.active = false;
                let _ = sub.queue.push(resync);
                sub.notify.notify_one();
                break;
            }
            Ok(WireWatchEvent::Baseline(_)) => {
                break;
            }
            Err(_) => {
                let resync =
                    host.invalidate_session(sub.generation, &sub.scope, &sub.observer_view);
                sub.active = false;
                let _ = sub.queue.push(resync);
                sub.notify.notify_one();
                break;
            }
        }
    }
}

/// Running local WebTransport presence server bound to an ephemeral loopback
/// port with a self-signed TLS certificate.
pub(crate) struct NetworkedPresenceServer {
    addr: SocketAddr,
    cert_hash: Sha256Digest,
    hub: Arc<PresenceHub>,
    shutdown_tx: watch::Sender<bool>,
    accept_task: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for NetworkedPresenceServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetworkedPresenceServer")
            .field("addr", &self.addr)
            .field("hub", &self.hub)
            .finish_non_exhaustive()
    }
}

impl NetworkedPresenceServer {
    /// Starts a new WebTransport presence server on `127.0.0.1:0` with a fresh
    /// self-signed certificate.
    pub(crate) fn start(hub: Arc<PresenceHub>) -> Result<Self, ProtocolError> {
        let identity = Identity::self_signed(["localhost", "127.0.0.1"])
            .map_err(|err| ProtocolError::Io(format!("self-signed certificate error: {err}")))?;
        let cert_hash = identity
            .certificate_chain()
            .as_slice()
            .first()
            .ok_or_else(|| ProtocolError::Io("empty certificate chain".to_owned()))?
            .hash();

        let bind_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let config = ServerConfig::builder()
            .with_bind_address(bind_addr)
            .with_identity(identity)
            .build();
        let endpoint = Endpoint::server(config)
            .map_err(|err| ProtocolError::Io(format!("WebTransport bind error: {err}")))?;
        let addr = endpoint
            .local_addr()
            .map_err(|err| ProtocolError::Io(format!("local_addr error: {err}")))?;

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let accept_hub = Arc::clone(&hub);
        let accept_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    incoming = endpoint.accept() => {
                        let conn_hub = Arc::clone(&accept_hub);
                        let conn_shutdown = shutdown_rx.clone();
                        tokio::spawn(async move {
                            let _ = handle_incoming_session(incoming, conn_hub, conn_shutdown).await;
                        });
                    }
                }
            }
        });

        Ok(Self {
            addr,
            cert_hash,
            hub,
            shutdown_tx,
            accept_task: Some(accept_task),
        })
    }

    /// Returns the `https://127.0.0.1:<port>` WebTransport URL for clients.
    #[must_use]
    pub(crate) fn url(&self) -> String {
        format!("https://127.0.0.1:{}", self.addr.port())
    }

    /// Returns the SHA-256 certificate digest for client certificate pinning.
    #[must_use]
    pub(crate) fn cert_hash(&self) -> Sha256Digest {
        self.cert_hash.clone()
    }

    /// Stops accepting new connections and terminates active stream tasks.
    pub(crate) async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = self.accept_task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for NetworkedPresenceServer {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

async fn handle_incoming_session(
    incoming: wtransport::endpoint::IncomingSession,
    hub: Arc<PresenceHub>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), ProtocolError> {
    let session_request = incoming
        .await
        .map_err(|err| ProtocolError::Io(err.to_string()))?;
    let connection = session_request
        .accept()
        .await
        .map_err(|err| ProtocolError::Io(err.to_string()))?;

    let max_frame = hub.options().max_frame_bytes;

    // First bidirectional stream must authenticate the WebTransport session.
    let (mut auth_send, mut auth_recv) = connection
        .accept_bi()
        .await
        .map_err(|err| ProtocolError::Io(err.to_string()))?;

    let Some(auth_req) = read_envelope::<AuthRequest>(&mut auth_recv, max_frame).await? else {
        return Ok(());
    };
    let auth_resp = hub.authenticate(&auth_req.token);
    let principal = match &auth_resp {
        AuthResponse::Accepted { principal, .. } => Some(principal.clone()),
        AuthResponse::Rejected { .. } => None,
    };
    write_envelope(&mut auth_send, &auth_resp, max_frame).await?;
    let _ = auth_send.finish().await;

    let Some(principal) = principal else {
        connection.close(1_u32.into(), b"authentication rejected");
        return Ok(());
    };

    // Accept subsequent RPC and Watch bidirectional streams on this authenticated connection.
    serve_authenticated_connection(connection, principal, hub, &mut shutdown_rx).await
}

async fn serve_authenticated_connection(
    connection: Connection,
    principal: PrincipalId,
    hub: Arc<PresenceHub>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<(), ProtocolError> {
    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    connection.close(0_u32.into(), b"server shutdown");
                    break;
                }
            }
            bi = connection.accept_bi() => {
                let (send, recv) = match bi {
                    Ok(pair) => pair,
                    Err(_) => break,
                };
                let stream_hub = Arc::clone(&hub);
                let stream_principal = principal.clone();
                let stream_shutdown = shutdown_rx.clone();
                tokio::spawn(async move {
                    let _ = handle_stream(send, recv, stream_principal, stream_hub, stream_shutdown).await;
                });
            }
        }
    }
    Ok(())
}

async fn handle_stream(
    mut send: wtransport::SendStream,
    mut recv: wtransport::RecvStream,
    principal: PrincipalId,
    hub: Arc<PresenceHub>,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<(), ProtocolError> {
    let max_frame = hub.options().max_frame_bytes;
    let Some(kind) = read_envelope::<StreamKind>(&mut recv, max_frame).await? else {
        return Ok(());
    };

    match kind {
        StreamKind::Rpc(rpc) => {
            let response = match rpc {
                crate::protocol::RpcRequest::Publish(req) => hub.handle_publish(&principal, req),
                crate::protocol::RpcRequest::Retract(req) => hub.handle_retract(&principal, req),
                crate::protocol::RpcRequest::ObserveRoster { room } => {
                    hub.handle_observe_roster(&principal, &room)
                }
            };
            match write_envelope(&mut send, &response, max_frame).await {
                Ok(()) => {}
                Err(ProtocolError::FrameTooLarge { len, max }) => {
                    let fallback = RpcResponse::Error {
                        code: RpcErrorCode::LimitExceeded,
                        message: format!(
                            "response frame ({len} bytes) exceeds maximum ({max} bytes)"
                        ),
                    };
                    let _ = write_envelope(&mut send, &fallback, max_frame).await;
                }
                Err(err) => return Err(err),
            }
            let _ = send.finish().await;
            Ok(())
        }
        StreamKind::Watch => {
            let Some((sub_id, notify)) = hub.register_subscriber(&principal) else {
                let _ = send.finish().await;
                return Ok(());
            };

            let (stream_close_tx, mut stream_close_rx) = watch::channel(false);
            let writer_hub = Arc::clone(&hub);
            let mut writer_shutdown = shutdown_rx.clone();
            let mut writer_task = tokio::spawn(async move {
                loop {
                    if let Some(event) = writer_hub.pop_subscriber_event(sub_id) {
                        if write_envelope(&mut send, &event, max_frame).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    tokio::select! {
                        biased;
                        _ = stream_close_rx.changed() => {
                            if *stream_close_rx.borrow() {
                                break;
                            }
                        }
                        _ = writer_shutdown.changed() => {
                            if *writer_shutdown.borrow() {
                                break;
                            }
                        }
                        () = notify.notified() => {}
                    }
                }
                let _ = send.finish().await;
            });

            // Reader runs in its own task so `read_envelope` is never dropped
            // mid-frame unless writer termination explicitly aborts the stream.
            let reader_hub = Arc::clone(&hub);
            let reader_close_tx = stream_close_tx.clone();
            let mut reader_task = tokio::spawn(async move {
                while let Ok(Some(req)) =
                    read_envelope::<WireWatchRequest<NetSchema>>(&mut recv, max_frame).await
                {
                    match reader_hub.handle_watch_request(sub_id, &principal, &req) {
                        Ok(true) => {}
                        Ok(false) | Err(_) => break,
                    }
                }
                let _ = reader_close_tx.send(true);
            });

            // Coordinate termination in both directions so either half finishing
            // promptly tears down the other and releases the subscription.
            tokio::select! {
                _ = &mut reader_task => {
                    let _ = stream_close_tx.send(true);
                    let _ = writer_task.await;
                }
                _ = &mut writer_task => {
                    reader_task.abort();
                    let _ = reader_task.await;
                }
            }

            hub.unregister_subscriber(sub_id);
            Ok(())
        }
    }
}
