// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! WebTransport presence server wrapping [`ruthere_wire::watch::WatchHost`]
//! and per-subscriber [`ruthere_wire::watch::BoundedWatchQueue`]s.
//!
//! All authentication, session capability checks, observation timestamps,
//! lease durations, background lease expiry scheduling, retained-history
//! compaction, and visibility policy revisions are owned here at the
//! application/server layer rather than inside `ruthere`.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
    Capabilities, NetSchema, ObserverViewKey, PrincipalId, RoomId, RoomVisibility,
    RoomVisibilityPolicy, SessionGrant, StatusFacet, StatusFacetKind,
};

/// Default QUIC transport keep-alive interval preserving quiet watch streams
/// without extending application presence leases.
pub const DEFAULT_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(10);

/// Default QUIC transport maximum idle timeout.
///
/// Must stay strictly greater than [`DEFAULT_KEEP_ALIVE_INTERVAL`] so healthy
/// idle watchers remain connected across long presence leases while dead peers
/// still time out promptly.
pub const DEFAULT_MAX_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

static LAST_GENERATED_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Generates a fresh, strictly increasing non-zero restart epoch anchored to
/// wall-clock time so restarted servers trigger
/// [`ResyncReason::EpochMismatch`] on reconnecting watchers rather than
/// reusing epoch `1`.
#[must_use]
pub fn fresh_server_epoch() -> u64 {
    let wall_micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |dur| {
            u64::try_from(dur.as_micros()).unwrap_or(u64::MAX).max(1)
        });
    let mut current = LAST_GENERATED_EPOCH.load(Ordering::SeqCst);
    loop {
        let next = wall_micros.max(current.saturating_add(1));
        match LAST_GENERATED_EPOCH.compare_exchange(
            current,
            next,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => return next,
            Err(actual) => current = actual,
        }
    }
}

/// Monotonic server clock supporting deterministic tests and walkthroughs.
///
/// Guards against backward jumps with an atomic maximum update so observation
/// timestamps never regress.
#[derive(Debug)]
pub struct ManualClock {
    now: AtomicU64,
}

impl ManualClock {
    /// Creates a new clock initialized at `initial`.
    #[must_use]
    pub const fn new(initial: u64) -> Self {
        Self {
            now: AtomicU64::new(initial),
        }
    }

    /// Returns the current server [`Timestamp`].
    #[must_use]
    pub fn now(&self) -> Timestamp {
        Timestamp::new(self.now.load(Ordering::SeqCst))
    }

    /// Advances the clock to at least `target` (never moving backward).
    pub fn advance_to(&self, target: u64) -> Timestamp {
        let prev = self.now.fetch_max(target, Ordering::SeqCst);
        Timestamp::new(prev.max(target))
    }

    /// Advances the clock forward by `delta`.
    pub fn advance_by(&self, delta: u64) -> Timestamp {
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

/// Monotonic real-time millisecond clock backing live servers and automatic
/// background lease expiry.
#[derive(Debug)]
pub struct RealTimeClock {
    origin: Instant,
    base: u64,
    last: AtomicU64,
}

impl RealTimeClock {
    /// Creates a new real-time clock anchored at `base` milliseconds.
    #[must_use]
    pub fn new(base: u64) -> Self {
        Self {
            origin: Instant::now(),
            base,
            last: AtomicU64::new(base),
        }
    }

    /// Returns the current monotonic millisecond [`Timestamp`].
    #[must_use]
    pub fn now(&self) -> Timestamp {
        let elapsed = u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX);
        let candidate = self.base.saturating_add(elapsed);
        let prev = self.last.fetch_max(candidate, Ordering::SeqCst);
        Timestamp::new(prev.max(candidate))
    }
}

impl Default for RealTimeClock {
    fn default() -> Self {
        Self::new(1_000)
    }
}

/// Authoritative server clock source for [`PresenceHub`].
#[derive(Clone, Debug)]
pub enum PresenceClock {
    /// Deterministic manual clock for reproducible walkthroughs and tests.
    Manual(Arc<ManualClock>),
    /// Monotonic real-time millisecond clock for live servers with automatic
    /// `next_expiry()`-driven expiry scheduling.
    RealTime(Arc<RealTimeClock>),
}

impl PresenceClock {
    /// Returns the current server [`Timestamp`].
    #[must_use]
    pub fn now(&self) -> Timestamp {
        match self {
            Self::Manual(clock) => clock.now(),
            Self::RealTime(clock) => clock.now(),
        }
    }

    /// Returns `true` when this clock advances in real wall-clock time.
    #[must_use]
    pub const fn is_real_time(&self) -> bool {
        matches!(self, Self::RealTime(_))
    }

    /// Returns the real-time wait duration until `deadline`, or `None` for
    /// manually stepped clocks.
    #[must_use]
    pub fn duration_until(&self, deadline: Timestamp) -> Option<Duration> {
        match self {
            Self::Manual(_) => None,
            Self::RealTime(clock) => {
                let now = clock.now().get();
                Some(Duration::from_millis(deadline.get().saturating_sub(now)))
            }
        }
    }
}

impl From<Arc<ManualClock>> for PresenceClock {
    fn from(clock: Arc<ManualClock>) -> Self {
        Self::Manual(clock)
    }
}

impl From<Arc<RealTimeClock>> for PresenceClock {
    fn from(clock: Arc<RealTimeClock>) -> Self {
        Self::RealTime(clock)
    }
}

/// Configuration for [`PresenceHub`] and [`NetworkedPresenceServer`].
#[derive(Clone, Debug)]
pub struct PresenceServerOptions {
    /// Authoritative restart epoch advertised in [`ruthere_wire::v1::WatchPosition`].
    pub epoch: u64,
    /// Server-enforced presence lease duration in clock units.
    pub lease_duration: u64,
    /// Clock domain advertised on watch baselines.
    pub clock_domain: ClockDomain,
    /// Wire validation and delta batching limits enforced by [`WatchHost`].
    pub wire_limits: WireLimits,
    /// Maximum number of queued [`WireWatchEvent`]s per connected watcher
    /// before triggering [`ruthere_wire::v1::ResyncReason::SlowConsumer`].
    pub watch_queue_capacity: usize,
    /// Maximum encoded frame size in bytes enforced before allocation.
    pub max_frame_bytes: usize,
    /// Optional sliding window of retained change sequences kept before
    /// automatic compaction (`None` disables automatic compaction).
    pub max_retained_changes: Option<u64>,
    /// Optional QUIC transport keep-alive interval keeping quiet watch streams
    /// alive independently of presence leases.
    pub keep_alive_interval: Option<Duration>,
    /// Optional QUIC transport maximum idle timeout.
    pub max_idle_timeout: Option<Duration>,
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
            max_retained_changes: None,
            keep_alive_interval: Some(DEFAULT_KEEP_ALIVE_INTERVAL),
            max_idle_timeout: Some(DEFAULT_MAX_IDLE_TIMEOUT),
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
/// grants, server-side lease expiry, bounded admission accounting, retained
/// compaction, and per-watcher [`BoundedWatchQueue`]s.
pub struct PresenceHub {
    options: PresenceServerOptions,
    clock: PresenceClock,
    expiry_wakeup: Arc<Notify>,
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
    pub fn new(clock: impl Into<PresenceClock>, options: PresenceServerOptions) -> Self {
        let host =
            WatchHost::new(options.epoch, options.clock_domain).with_limits(options.wire_limits);
        let admission = AdmissionTracker::new(
            options.clock_domain,
            options.wire_limits,
            options.max_frame_bytes,
        );
        Self {
            options,
            clock: clock.into(),
            expiry_wakeup: Arc::new(Notify::new()),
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
    pub const fn options(&self) -> &PresenceServerOptions {
        &self.options
    }

    /// Returns the server's authoritative clock source.
    #[must_use]
    pub const fn clock(&self) -> &PresenceClock {
        &self.clock
    }

    /// Registers a bearer `token` bound to `grant`.
    pub fn register_token(&self, token: impl Into<String>, grant: SessionGrant) {
        let mut inner = self.inner.lock().expect("hub mutex poisoned");
        let principal = grant.principal.clone();
        inner.tokens.insert(token.into(), principal.clone());
        inner.grants.insert(principal, grant);
    }

    /// Registers standard demo tokens (`tok-alice`, `tok-bob`, `tok-auditor`)
    /// scoped to `room`.
    pub fn register_demo_tokens(&self, room: &RoomId) {
        self.register_token(
            "tok-alice",
            SessionGrant::new(PrincipalId::new("alice"), Capabilities::READ_WRITE)
                .with_team_room(room.clone()),
        );
        self.register_token(
            "tok-bob",
            SessionGrant::new(PrincipalId::new("bob"), Capabilities::READ_WRITE)
                .with_team_room(room.clone()),
        );
        self.register_token(
            "tok-auditor",
            SessionGrant::new(PrincipalId::new("auditor"), Capabilities::OBSERVE_ONLY)
                .with_observable_room(room.clone()),
        );
    }

    /// Mutates the authorization grant for `principal`, increments its
    /// `policy_revision`, and invalidates all active watch streams belonging
    /// to that principal with `ScopeOrPolicyChanged`.
    ///
    /// Disconnected watchers for `principal` will observe the changed
    /// [`ruthere_wire::v1::ViewToken`] on their next `Resume` and automatically
    /// receive `ResyncRequired(ScopeOrPolicyChanged)`.
    pub fn update_grant<F>(&self, principal: &PrincipalId, mutate: F) -> bool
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

    /// Returns the earliest scheduled lease expiry timestamp, if any.
    #[must_use]
    pub fn next_expiry(&self) -> Option<Timestamp> {
        let inner = self.inner.lock().expect("hub mutex poisoned");
        inner.host.server().next_expiry()
    }

    /// Returns the real-time wait duration until the earliest lease deadline,
    /// or `None` when no expiring entries exist or a manual clock is in use.
    #[must_use]
    pub fn next_expiry_wait(&self) -> Option<Duration> {
        let deadline = self.next_expiry()?;
        self.clock.duration_until(deadline)
    }

    /// Expires all entries whose server lease deadline has elapsed at the
    /// current server clock and fans out server-authoritative `Expired` deltas
    /// to active watchers.
    pub fn expire_now(&self) -> usize {
        let mut inner = self.inner.lock().expect("hub mutex poisoned");
        let now = self.clock.now();
        let expired = expire_and_sync_admission_locked(&mut inner, now);
        if expired > 0 {
            fanout_deltas_locked(&mut inner, self.options.max_frame_bytes);
            enforce_retained_window_locked(&mut inner, self.options.max_retained_changes);
        }
        expired
    }

    /// Compacts retained store changes with `sequence <= through`.
    pub fn compact_changes_through(&self, through: u64) -> usize {
        let mut inner = self.inner.lock().expect("hub mutex poisoned");
        inner.host.compact_changes_through(through)
    }

    /// Returns the store's latest recorded change sequence.
    #[must_use]
    pub fn last_sequence(&self) -> u64 {
        let inner = self.inner.lock().expect("hub mutex poisoned");
        inner.host.server().last_sequence()
    }

    /// Returns the store's retained floor sequence.
    #[must_use]
    pub fn retained_floor_sequence(&self) -> u64 {
        let inner = self.inner.lock().expect("hub mutex poisoned");
        inner.host.server().retained_floor_sequence()
    }

    /// Returns the number of live entries currently stored on the server.
    #[must_use]
    pub fn live_entry_count(&self) -> usize {
        let inner = self.inner.lock().expect("hub mutex poisoned");
        inner.host.stats().active_entries
    }

    /// Returns cumulative dropped events across all currently registered
    /// watcher queues.
    #[must_use]
    pub fn total_dropped_watch_events(&self) -> u64 {
        let inner = self.inner.lock().expect("hub mutex poisoned");
        inner
            .subscribers
            .values()
            .map(|sub| sub.queue.dropped_events())
            .sum()
    }

    /// Returns the number of currently registered watch stream subscribers.
    #[must_use]
    pub fn subscriber_count(&self) -> usize {
        let inner = self.inner.lock().expect("hub mutex poisoned");
        inner.subscribers.len()
    }

    /// Handles a publication at an explicit observation timestamp (used in
    /// tests to verify explicit `IgnoredStale` receipts).
    pub fn handle_publish_at(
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
    pub fn handle_publish(&self, principal: &PrincipalId, req: PublishRequest) -> RpcResponse {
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
        let max_retained = self.options.max_retained_changes;
        let expired = expire_and_sync_admission_locked(inner, now);

        let Some(grant) = inner.grants.get(principal).cloned() else {
            if expired > 0 {
                fanout_deltas_locked(inner, max_frame_bytes);
                enforce_retained_window_locked(inner, max_retained);
            }
            return RpcResponse::Error {
                code: RpcErrorCode::Unauthorized,
                message: "session grant no longer exists".to_owned(),
            };
        };

        if !grant.capabilities.publish {
            if expired > 0 {
                fanout_deltas_locked(inner, max_frame_bytes);
                enforce_retained_window_locked(inner, max_retained);
            }
            return RpcResponse::Error {
                code: RpcErrorCode::Forbidden,
                message: format!("principal `{principal}` lacks publish capability"),
            };
        }

        if !grant.publishable_rooms.contains(&req.room) {
            if expired > 0 {
                fanout_deltas_locked(inner, max_frame_bytes);
                enforce_retained_window_locked(inner, max_retained);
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
                enforce_retained_window_locked(inner, max_retained);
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
                    enforce_retained_window_locked(inner, max_retained);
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
                self.expiry_wakeup.notify_one();
                (
                    PublishReceiptOutcome::Recorded,
                    Some(expires_at),
                    Some(sequence),
                )
            }
            PublishOutcome::Refreshed => {
                inner.admission.commit_publish(plan);
                self.expiry_wakeup.notify_one();
                (PublishReceiptOutcome::Refreshed, Some(expires_at), None)
            }
            PublishOutcome::IgnoredStale => (PublishReceiptOutcome::IgnoredStale, None, None),
        };

        if receipt_outcome == PublishReceiptOutcome::Recorded || expired > 0 {
            fanout_deltas_locked(inner, max_frame_bytes);
            enforce_retained_window_locked(inner, max_retained);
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
    pub fn handle_retract(&self, principal: &PrincipalId, req: RetractRequest) -> RpcResponse {
        let mut inner = self.inner.lock().expect("hub mutex poisoned");
        let now = self.clock.now();
        let max_frame_bytes = self.options.max_frame_bytes;
        let max_retained = self.options.max_retained_changes;
        let expired = expire_and_sync_admission_locked(&mut inner, now);

        let Some(grant) = inner.grants.get(principal).cloned() else {
            if expired > 0 {
                fanout_deltas_locked(&mut inner, max_frame_bytes);
                enforce_retained_window_locked(&mut inner, max_retained);
            }
            return RpcResponse::Error {
                code: RpcErrorCode::Unauthorized,
                message: "session grant no longer exists".to_owned(),
            };
        };

        if !grant.capabilities.publish || !grant.publishable_rooms.contains(&req.room) {
            if expired > 0 {
                fanout_deltas_locked(&mut inner, max_frame_bytes);
                enforce_retained_window_locked(&mut inner, max_retained);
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
            enforce_retained_window_locked(&mut inner, max_retained);
        }

        RpcResponse::Retracted { sequence }
    }

    /// Handles a snapshot-oriented server-authoritative roster query for `room`.
    pub fn handle_observe_roster(&self, principal: &PrincipalId, room: &RoomId) -> RpcResponse {
        let mut inner = self.inner.lock().expect("hub mutex poisoned");
        let now = self.clock.now();
        let max_frame_bytes = self.options.max_frame_bytes;
        let max_retained = self.options.max_retained_changes;
        let expired = expire_and_sync_admission_locked(&mut inner, now);
        if expired > 0 {
            fanout_deltas_locked(&mut inner, max_frame_bytes);
            enforce_retained_window_locked(&mut inner, max_retained);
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
        let max_retained = self.options.max_retained_changes;
        let expired = expire_and_sync_admission_locked(&mut inner, now);
        if expired > 0 {
            fanout_deltas_locked(&mut inner, max_frame_bytes);
            enforce_retained_window_locked(&mut inner, max_retained);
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
/// `inner.admission` in `O(expired log n)` time.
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

fn enforce_retained_window_locked(inner: &mut HubInner, max_retained: Option<u64>) {
    let Some(window) = max_retained else {
        return;
    };
    let last_seq = inner.host.server().last_sequence();
    if last_seq > window {
        let _ = inner.host.compact_changes_through(last_seq - window);
    }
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

/// Running WebTransport presence server with a self-signed TLS certificate,
/// QUIC keepalive configuration, and optional `next_expiry()`-driven
/// background expiry scheduler.
pub struct NetworkedPresenceServer {
    addr: SocketAddr,
    cert_hash: Sha256Digest,
    hub: Arc<PresenceHub>,
    shutdown_tx: watch::Sender<bool>,
    accept_task: Option<JoinHandle<()>>,
    expiry_task: Option<JoinHandle<()>>,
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
    pub fn start(hub: Arc<PresenceHub>) -> Result<Self, ProtocolError> {
        Self::start_bound(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), hub, &[])
    }

    /// Starts a new WebTransport presence server bound to `bind_addr` with
    /// optional additional Subject Alternative Names on the generated
    /// self-signed certificate.
    pub fn start_bound(
        bind_addr: SocketAddr,
        hub: Arc<PresenceHub>,
        extra_sans: &[String],
    ) -> Result<Self, ProtocolError> {
        let mut sans: Vec<String> = vec![
            "localhost".to_owned(),
            "127.0.0.1".to_owned(),
            "::1".to_owned(),
        ];
        if !bind_addr.ip().is_unspecified() && !bind_addr.ip().is_loopback() {
            let bind_str = bind_addr.ip().to_string();
            if !sans.contains(&bind_str) {
                sans.push(bind_str);
            }
        }
        for san in extra_sans {
            if !sans.contains(san) {
                sans.push(san.clone());
            }
        }
        let san_refs: Vec<&str> = sans.iter().map(String::as_str).collect();
        let identity = Identity::self_signed(san_refs)
            .map_err(|err| ProtocolError::Io(format!("self-signed certificate error: {err}")))?;
        let cert_hash = identity
            .certificate_chain()
            .as_slice()
            .first()
            .ok_or_else(|| ProtocolError::Io("empty certificate chain".to_owned()))?
            .hash();

        let builder = ServerConfig::builder()
            .with_bind_address(bind_addr)
            .with_identity(identity)
            .keep_alive_interval(hub.options().keep_alive_interval)
            .max_idle_timeout(hub.options().max_idle_timeout)
            .map_err(|err| ProtocolError::Io(format!("invalid max_idle_timeout: {err:?}")))?;
        let config = builder.build();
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

        let expiry_task = if hub.clock().is_real_time() {
            let expiry_hub = Arc::clone(&hub);
            let mut expiry_shutdown = shutdown_tx.subscribe();
            Some(tokio::spawn(async move {
                run_expiry_scheduler(expiry_hub, &mut expiry_shutdown).await;
            }))
        } else {
            None
        };

        Ok(Self {
            addr,
            cert_hash,
            hub,
            shutdown_tx,
            accept_task: Some(accept_task),
            expiry_task,
        })
    }

    /// Returns the actual bound socket address.
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Returns a directly dialable WebTransport URL for this server (mapping
    /// wildcard binds `0.0.0.0` / `::` to loopback `127.0.0.1` / `[::1]`).
    #[must_use]
    pub fn url(&self) -> String {
        match self.addr.ip() {
            IpAddr::V4(v4) if v4.is_unspecified() => {
                format!("https://127.0.0.1:{}", self.addr.port())
            }
            IpAddr::V4(v4) => format!("https://{v4}:{}", self.addr.port()),
            IpAddr::V6(v6) if v6.is_unspecified() => {
                format!("https://[::1]:{}", self.addr.port())
            }
            IpAddr::V6(v6) => format!("https://[{v6}]:{}", self.addr.port()),
        }
    }

    /// Returns the SHA-256 certificate digest for client certificate pinning.
    #[must_use]
    pub fn cert_hash(&self) -> Sha256Digest {
        self.cert_hash.clone()
    }

    /// Stops accepting new connections, stops the background expiry scheduler,
    /// and terminates active stream tasks.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = self.accept_task.take() {
            let _ = task.await;
        }
        if let Some(task) = self.expiry_task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for NetworkedPresenceServer {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// Drives background lease expiry from [`PresenceHub::next_expiry_wait`] so
/// silent lease expiration reaches idle watchers without waiting for incoming
/// client traffic.
async fn run_expiry_scheduler(hub: Arc<PresenceHub>, shutdown_rx: &mut watch::Receiver<bool>) {
    let wakeup = Arc::clone(&hub.expiry_wakeup);
    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        // Register the notification listener before reading `next_expiry_wait`
        // so publications racing with this check never lose a wakeup.
        let notified = wakeup.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        match hub.next_expiry_wait() {
            Some(Duration::ZERO) => {
                let _ = hub.expire_now();
            }
            Some(delay) => {
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    () = &mut notified => {}
                    () = tokio::time::sleep(delay) => {
                        let _ = hub.expire_now();
                    }
                }
            }
            None => {
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    () = &mut notified => {}
                }
            }
        }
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
