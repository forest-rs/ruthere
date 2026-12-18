// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use alloc::collections::VecDeque;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::Cell;
use core::fmt::Debug;
use core::future::Future;
use core::marker::PhantomData;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use ruthere::{PresenceEntryKey, PublishOutcome, WatchScope, by_visibility_label};
use ruthere_core::{
    Activity, Availability, Expiry, ExtensionFacet, Never, PresenceAddress, PresenceSchema,
    PresenceUpdate, Schema, Timestamp, Visibility,
};

use super::{
    ApplyOutcome, AsyncWatcher, BoundedWatchQueue, QueuePushOutcome, RemoteReplica, ReplicaError,
    ReplicaState, WatchHost, WatchStepOutcome, WatchTransport,
};
use crate::v1::{
    ResyncReason, ViewToken, WatchPosition, WireDeltaBatch, WireWatchEvent, WireWatchRequest,
};
use crate::{ClockDomain, WireError, WireLimitKind, WireLimits};

type TestSchema = Schema<String, String, u64, u64, String>;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct IndexedFacet(u16);

impl ExtensionFacet for IndexedFacet {
    type Kind = u16;
    fn kind(&self) -> Self::Kind {
        self.0
    }
}

type IndexedSchema = Schema<String, String, u64, u64, String, IndexedFacet>;

/// Intentionally implements none of `Send`, `Sync`, `Clone`, `Copy`, `Debug`,
/// `PartialEq`, `Eq`, or `Hash`.
struct HostileSchema(PhantomData<Rc<()>>);

impl PresenceSchema for HostileSchema {
    type Subject = String;
    type Context = String;
    type Resource = u64;
    type Origin = u64;
    type Visibility = String;
    type Extension = Never;
}

/// Minimal `no_std` single-poll executor for immediately-ready async tests.
fn block_on_ready<F: Future>(future: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut pinned = pin!(future);
    match pinned.as_mut().poll(&mut cx) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("test future unexpectedly returned Poll::Pending"),
    }
}

#[test]
fn hostile_schema_marker_preserves_watch_type_traits() {
    fn assert_traits<T: Clone + Debug + Send + Sync>() {}
    fn assert_send_sync_debug<T: Debug + Send + Sync>() {}

    assert_send_sync_debug::<WatchHost<HostileSchema>>();
    assert_traits::<BoundedWatchQueue<HostileSchema>>();
    assert_traits::<RemoteReplica<HostileSchema>>();
    assert_send_sync_debug::<AsyncWatcher<HostileSchema, ()>>();
}

#[test]
fn host_and_replica_stay_exact_across_publish_hide_reveal_retract_and_expire() {
    let mut host = WatchHost::<TestSchema>::new(7, ClockDomain::UnixMillis);
    let public_only =
        by_visibility_label(|vis: &Visibility<String>| matches!(vis, Visibility::Public));
    let scope = WatchScope::Context("room-1".to_string());
    let observer_view = ("viewer-public", 1_u64);
    let view = host.view_token(&observer_view, &scope);

    let addr_a = PresenceAddress::new("alice".into(), "room-1".into(), Some(1));
    let addr_b = PresenceAddress::new("bob".into(), "room-1".into(), Some(2));
    let key_a = PresenceEntryKey::new(addr_a.clone(), 1);
    let key_b = PresenceEntryKey::new(addr_b.clone(), 2);

    // Seed initial baseline with one public and one private entry.
    assert_eq!(
        host.receive(
            PresenceUpdate::new(
                addr_a.clone(),
                1,
                Visibility::Public,
                Timestamp::new(10),
                Expiry::At(Timestamp::new(100)),
            )
            .set_availability(Availability::Available)
            .set_activity(Activity::Editing),
        ),
        PublishOutcome::Recorded(1)
    );
    assert_eq!(
        host.receive(
            PresenceUpdate::new(
                addr_b.clone(),
                2,
                Visibility::Private,
                Timestamp::new(10),
                Expiry::At(Timestamp::new(80)),
            )
            .set_activity(Activity::Observing),
        ),
        PublishOutcome::Recorded(2)
    );

    let limits = WireLimits::default();
    let mut replica = RemoteReplica::<TestSchema>::new();
    let sub_req = replica.begin_request(&scope);
    let baseline_event = host
        .handle_request(&sub_req, &observer_view, &public_only)
        .expect("baseline should succeed");
    assert_eq!(
        replica.apply_event(baseline_event, &limits),
        Ok(ApplyOutcome::BaselineApplied {
            position: WatchPosition::new(7, view, 2),
            snapshot_count: 1,
        })
    );
    assert_eq!(
        replica.clock_domain(),
        Some(ClockDomain::UnixMillis),
        "baseline should record server clock domain"
    );
    assert_eq!(
        replica.snapshots(),
        host.server()
            .store()
            .snapshots_in_scope_visible(&scope, &public_only),
        "replica baseline must match authoritative visible store"
    );

    // Hide alice (Public -> Private), reveal bob (Private -> Public with no facets),
    // retract alice while hidden, and expire bob.
    let _ = host.receive(PresenceUpdate::new(
        addr_a.clone(),
        1,
        Visibility::Private,
        Timestamp::new(20),
        Expiry::At(Timestamp::new(100)),
    ));
    let _ = host.receive(PresenceUpdate::new(
        addr_b.clone(),
        2,
        Visibility::Public,
        Timestamp::new(25),
        Expiry::At(Timestamp::new(80)),
    ));

    let delta = host
        .poll(
            replica.generation(),
            &scope,
            &observer_view,
            &public_only,
            replica.position().unwrap(),
        )
        .expect("delta poll should succeed");
    let applied = replica
        .apply_event(delta, &limits)
        .expect("delta should apply cleanly");
    assert_eq!(
        applied,
        ApplyOutcome::DeltaApplied {
            position: WatchPosition::new(7, view, 4),
            applied_changes: 2,
        }
    );
    assert_eq!(
        replica.snapshot(&key_a),
        None,
        "hidden entry must be removed from replica"
    );
    assert_eq!(
        replica
            .snapshot(&key_b)
            .expect("revealed entry must appear in replica")
            .activity(),
        Some(Activity::Observing),
        "revealed entry must preserve facets asserted while hidden"
    );
    assert_eq!(
        replica.snapshots(),
        host.server()
            .store()
            .snapshots_in_scope_visible(&scope, &public_only),
        "replica must match store after Hidden and Revealed transitions"
    );

    // Retract hidden alice (invisible) and expire visible bob.
    let _ = host.retract(&key_a);
    assert_eq!(host.expire(Timestamp::new(80)), 1, "bob should expire");

    let delta = host
        .poll(
            replica.generation(),
            &scope,
            &observer_view,
            &public_only,
            replica.position().unwrap(),
        )
        .expect("expiry delta poll should succeed");
    let applied = replica
        .apply_event(delta, &limits)
        .expect("expiry delta should apply");
    assert_eq!(
        applied,
        ApplyOutcome::DeltaApplied {
            position: WatchPosition::new(7, view, 6),
            applied_changes: 1,
        }
    );
    assert!(
        replica.is_empty(),
        "replica must be empty after bob expires"
    );
    assert_eq!(
        replica.snapshot(&key_b),
        None,
        "expired entry must be removed"
    );
}

#[test]
fn reconnect_after_visibility_narrowing_or_widening_requires_resync() {
    let mut host = WatchHost::<TestSchema>::new(12, ClockDomain::UnixMillis);
    let scope = WatchScope::Context("room-1".to_string());
    let limits = WireLimits::default();

    let public_addr = PresenceAddress::new("alice".into(), "room-1".into(), Some(1));
    let secret_addr = PresenceAddress::new("bob".into(), "room-1".into(), Some(2));
    let _ = host.receive(PresenceUpdate::new(
        public_addr,
        1,
        Visibility::Public,
        Timestamp::new(10),
        Expiry::Never,
    ));
    let _ = host.receive(PresenceUpdate::new(
        secret_addr,
        2,
        Visibility::Restricted("team".into()),
        Timestamp::new(11),
        Expiry::Never,
    ));

    let allow_team = by_visibility_label(|vis: &Visibility<String>| {
        matches!(vis, Visibility::Public | Visibility::Restricted(..))
    });
    let public_only =
        by_visibility_label(|vis: &Visibility<String>| matches!(vis, Visibility::Public));

    // Direction 1: Permissions NARROW while disconnected, with zero store writes.
    let mut narrowing = RemoteReplica::<TestSchema>::new();
    let req1 = narrowing.begin_request(&scope);
    let base1 = host
        .handle_request(&req1, &("user-1", 1_u64), &allow_team)
        .expect("initial broader baseline should succeed");
    let _ = narrowing.apply_event(base1, &limits).unwrap();
    assert_eq!(
        narrowing.len(),
        2,
        "broader policy initially sees 2 entries"
    );

    // Reconnect after policy revision bumped (narrowed to public_only), zero store writes.
    let resume_narrow = narrowing.begin_request(&scope);
    let resync_narrow = host
        .handle_request(&resume_narrow, &("user-1", 2_u64), &public_only)
        .expect("resume after narrowing should return ResyncRequired");
    assert_eq!(
        narrowing.apply_event(resync_narrow, &limits),
        Ok(ApplyOutcome::ResyncRequired(
            ResyncReason::ScopeOrPolicyChanged
        )),
        "narrowing permissions while disconnected must force baseline resync"
    );
    assert!(
        narrowing.is_empty(),
        "revoked entries must be cleared immediately"
    );

    let resub_narrow = narrowing.begin_request(&scope);
    let fresh_narrow = host
        .handle_request(&resub_narrow, &("user-1", 2_u64), &public_only)
        .expect("replacement baseline should succeed");
    let _ = narrowing.apply_event(fresh_narrow, &limits).unwrap();
    assert_eq!(narrowing.len(), 1, "narrowed baseline sees exactly 1 entry");

    // Direction 2: Permissions WIDEN while disconnected, with zero store writes.
    let mut widening = RemoteReplica::<TestSchema>::new();
    let req2 = widening.begin_request(&scope);
    let base2 = host
        .handle_request(&req2, &("user-2", 1_u64), &public_only)
        .expect("initial narrower baseline should succeed");
    let _ = widening.apply_event(base2, &limits).unwrap();
    assert_eq!(widening.len(), 1, "narrower policy initially sees 1 entry");

    let resume_wide = widening.begin_request(&scope);
    let resync_wide = host
        .handle_request(&resume_wide, &("user-2", 2_u64), &allow_team)
        .expect("resume after widening should return ResyncRequired");
    assert_eq!(
        widening.apply_event(resync_wide, &limits),
        Ok(ApplyOutcome::ResyncRequired(
            ResyncReason::ScopeOrPolicyChanged
        )),
        "widening permissions while disconnected must force baseline resync"
    );

    let resub_wide = widening.begin_request(&scope);
    let fresh_wide = host
        .handle_request(&resub_wide, &("user-2", 2_u64), &allow_team)
        .expect("replacement baseline should succeed");
    let _ = widening.apply_event(fresh_wide, &limits).unwrap();
    assert_eq!(widening.len(), 2, "widened baseline sees both entries");

    // Direction 3: Resuming under a different scope with the same observer policy revision
    // also forces ScopeOrPolicyChanged because scope is bound into ViewToken.
    let bad_scope_resume = widening.begin_request(&WatchScope::All);
    let resync_scope = host
        .handle_request(&bad_scope_resume, &("user-2", 2_u64), &allow_team)
        .expect("scope change on Resume should return ResyncRequired");
    assert_eq!(
        widening.apply_event(resync_scope, &limits),
        Ok(ApplyOutcome::ResyncRequired(
            ResyncReason::ScopeOrPolicyChanged
        )),
        "changing WatchScope on Resume must force baseline resync"
    );
}

#[test]
fn delayed_baseline_cannot_roll_back_synced_replica_or_reapply_after_invalidation() {
    let mut host = WatchHost::<TestSchema>::new(20, ClockDomain::Logical);
    let allow_all = by_visibility_label(|_: &Visibility<String>| true);
    let public_only =
        by_visibility_label(|vis: &Visibility<String>| matches!(vis, Visibility::Public));
    let scope = WatchScope::All;
    let limits = WireLimits::default();

    let addr_1 = PresenceAddress::new("alice".into(), "room".into(), Some(1));
    let addr_2 = PresenceAddress::new("bob".into(), "room".into(), Some(2));

    let _ = host.receive(PresenceUpdate::new(
        addr_1,
        1,
        Visibility::Public,
        Timestamp::new(1),
        Expiry::Never,
    ));
    let mut replica = RemoteReplica::<TestSchema>::new();
    let req1 = replica.begin_request(&scope);
    let older_baseline = host
        .handle_request(&req1, &("viewer", 1_u64), &allow_all)
        .unwrap();
    let _ = replica
        .apply_event(older_baseline.clone(), &limits)
        .unwrap();
    assert_eq!(replica.len(), 1);

    // Advance replica via delta to sequence 2 with 2 entries.
    let _ = host.receive(PresenceUpdate::new(
        addr_2,
        2,
        Visibility::Private,
        Timestamp::new(2),
        Expiry::Never,
    ));
    let delta = host
        .poll(
            replica.generation(),
            &scope,
            &("viewer", 1_u64),
            &allow_all,
            replica.position().unwrap(),
        )
        .unwrap();
    let _ = replica.apply_event(delta, &limits).unwrap();
    assert_eq!(
        replica.len(),
        2,
        "replica has advanced to 2 entries at seq 2"
    );

    // 1. Replaying the older baseline at seq 1 (same generation) must NOT roll back replica!
    assert_eq!(
        replica.apply_event(older_baseline.clone(), &limits),
        Ok(ApplyOutcome::StaleEventIgnored),
        "older baseline within same (epoch, view) must be ignored"
    );
    assert_eq!(
        replica.len(),
        2,
        "delayed baseline must not roll back synced replica entries"
    );
    assert_eq!(replica.position().unwrap().sequence, 2);

    // 2. After ScopeOrPolicyChanged invalidation, replaying the old broader
    // baseline from generation 1 must be ignored.
    let broader_baseline_seq2 = host
        .baseline(replica.generation(), &scope, &("viewer", 1_u64), &allow_all)
        .unwrap();
    replica.invalidate(ResyncReason::ScopeOrPolicyChanged);
    assert!(replica.is_empty());

    assert_eq!(
        replica.apply_event(WireWatchEvent::Baseline(broader_baseline_seq2), &limits),
        Ok(ApplyOutcome::StaleEventIgnored),
        "stale broader baseline from invalidated generation must never be reapplied"
    );
    assert!(
        replica.is_empty(),
        "replica must remain empty until a baseline for the fresh generation arrives"
    );

    // 3. Unsolicited future generation is rejected with UnexpectedGeneration.
    let future_baseline = host
        .baseline(
            replica.generation() + 10,
            &scope,
            &("viewer", 2_u64),
            &public_only,
        )
        .unwrap();
    assert_eq!(
        replica.apply_event(WireWatchEvent::Baseline(future_baseline), &limits),
        Err(ReplicaError::UnexpectedGeneration {
            expected: replica.generation(),
            actual: replica.generation() + 10,
        })
    );

    // 4. Legitimate Subscribe with fresh generation succeeds cleanly, even on a
    // restarted server whose sequence reset to 0.
    let restarted_host = WatchHost::<TestSchema>::new(21, ClockDomain::Logical);
    let fresh_sub = replica.begin_request(&scope);
    let fresh_base = restarted_host
        .handle_request(&fresh_sub, &("viewer", 2_u64), &public_only)
        .unwrap();
    assert_eq!(
        replica.apply_event(fresh_base, &limits),
        Ok(ApplyOutcome::BaselineApplied {
            position: restarted_host.position_for(&("viewer", 2_u64), &scope),
            snapshot_count: 0,
        }),
        "legitimate restart recovery baseline with matching generation must succeed"
    );
}

#[test]
fn borrowed_baseline_matches_canonical_order_and_clones_visible_facets_once() {
    #[derive(Debug, PartialEq)]
    struct Tracked(u8, Rc<Cell<usize>>);

    impl Clone for Tracked {
        fn clone(&self) -> Self {
            self.1.set(self.1.get() + 1);
            Self(self.0, Rc::clone(&self.1))
        }
    }

    impl ExtensionFacet for Tracked {
        type Kind = u8;

        fn kind(&self) -> u8 {
            self.0
        }
    }

    type TrackedSchema = Schema<u64, u64, u64, u64, (), Tracked>;
    let mut host = WatchHost::<TrackedSchema>::new(7, ClockDomain::Logical);
    let clones = Rc::new(Cell::new(0));
    for (subject, room, visibility) in [
        (1, 9, Visibility::Private),
        (2, 9, Visibility::Public),
        (3, 8, Visibility::Public),
        (4, 9, Visibility::Public),
        (5, 9, Visibility::Public),
    ] {
        let _ = host.receive(
            PresenceUpdate::new(
                PresenceAddress::new(subject, room, Some(1)),
                2,
                visibility,
                Timestamp::new(10),
                Expiry::At(Timestamp::new(100)),
            )
            .set_extension(Tracked(2, Rc::clone(&clones)))
            .set_activity(Activity::Editing)
            .set_extension(Tracked(1, Rc::clone(&clones)))
            .set_last_seen(Timestamp::new(8))
            .set_availability(Availability::Busy),
        );
    }

    let scope = WatchScope::Context(9);
    let public = by_visibility_label(|v: &Visibility<()>| matches!(v, Visibility::Public));
    let expected = crate::v1::WireBaseline::from_canonical(
        3,
        host.position_for(&1, &scope),
        host.clock_domain(),
        &host
            .server()
            .store()
            .snapshots_in_scope_visible(&scope, &public),
    );
    clones.set(0);
    let baseline = host.baseline(3, &scope, &1, &public).unwrap();
    assert_eq!(clones.get(), 6);
    assert_eq!(baseline, expected);

    // Reject before copying the second visible entry or inspecting the third.
    let host = host.with_limits(WireLimits {
        max_snapshots_per_baseline: 1,
        ..WireLimits::default()
    });
    let inspected = Cell::new(0);
    let counting_public = by_visibility_label(|v: &Visibility<()>| {
        inspected.set(inspected.get() + 1);
        matches!(v, Visibility::Public)
    });
    clones.set(0);
    assert_eq!(
        host.baseline(3, &scope, &1, &counting_public),
        Err(WireError::LimitExceeded {
            kind: WireLimitKind::SnapshotsPerBaseline,
            actual: 2,
            max: 1,
        })
    );
    assert_eq!(inspected.get(), 3);
    assert_eq!(clones.get(), 2);

    let host = host.with_limits(WireLimits {
        max_facets_per_snapshot: 4,
        ..WireLimits::default()
    });
    clones.set(0);
    assert_eq!(
        host.baseline(3, &scope, &1, &public),
        Err(WireError::LimitExceeded {
            kind: WireLimitKind::FacetsPerSnapshot,
            actual: 5,
            max: 4,
        })
    );
    assert_eq!(clones.get(), 0);
}

#[test]
fn host_enforces_nested_wire_limits_on_outbound_deltas_and_baselines() {
    let limits = WireLimits::default(); // max_changes_per_update = 64, max_facets_per_snapshot = 64
    let mut host = WatchHost::<IndexedSchema>::new(1, ClockDomain::Logical).with_limits(limits);
    let allow_all = by_visibility_label(|_: &Visibility<String>| true);
    let scope = WatchScope::All;

    let mut replica = RemoteReplica::<IndexedSchema>::new();
    let sub = replica.begin_request(&scope);
    let base = host
        .handle_request(&sub, &1_u64, &allow_all)
        .expect("empty baseline fits limits");
    let _ = replica.apply_event(base, &limits).unwrap();

    // Publish an update carrying 65 distinct extension facets (> default limit 64).
    let mut oversized_update = PresenceUpdate::<IndexedSchema>::new(
        PresenceAddress::new("alice".into(), "room".into(), Some(1)),
        1,
        Visibility::Public,
        Timestamp::new(10),
        Expiry::Never,
    );
    for idx in 0..65_u16 {
        oversized_update = oversized_update.set_extension(IndexedFacet(idx));
    }
    assert_eq!(host.receive(oversized_update), PublishOutcome::Recorded(1));

    // Host must refuse to emit an outbound delta violating its own nested ChangesPerUpdate limit.
    let poll_err = host
        .poll(
            replica.generation(),
            &scope,
            &1_u64,
            &allow_all,
            replica.position().unwrap(),
        )
        .expect_err("host must reject outbound delta exceeding max_changes_per_update");
    assert_eq!(
        poll_err,
        WireError::LimitExceeded {
            kind: WireLimitKind::ChangesPerUpdate,
            actual: 65,
            max: 64,
        }
    );

    // Host must also refuse to emit an outbound baseline violating nested FacetsPerSnapshot limit.
    let base_err = host
        .baseline(replica.generation(), &scope, &1_u64, &allow_all)
        .expect_err("host must reject outbound baseline exceeding max_facets_per_snapshot");
    assert_eq!(
        base_err,
        WireError::LimitExceeded {
            kind: WireLimitKind::FacetsPerSnapshot,
            actual: 65,
            max: 64,
        }
    );
}

#[test]
fn bounded_host_poll_evaluates_visibility_linearly_not_quadratically() {
    let limits = WireLimits {
        max_changes_per_batch: 1,
        ..WireLimits::default()
    };
    let mut host = WatchHost::<TestSchema>::new(8, ClockDomain::Logical).with_limits(limits);
    let scope = WatchScope::All;

    let mut replica = RemoteReplica::<TestSchema>::new();
    let allow_all = by_visibility_label(|_: &Visibility<String>| true);
    let sub = replica.begin_request(&scope);
    let base = host.handle_request(&sub, &1_u64, &allow_all).unwrap();
    let _ = replica.apply_event(base, &limits).unwrap();

    for i in 1..=100_u64 {
        let _ = host.receive(PresenceUpdate::new(
            PresenceAddress::new("user".into(), "room".into(), Some(i)),
            i,
            Visibility::Public,
            Timestamp::new(i),
            Expiry::Never,
        ));
    }

    let evals = Cell::new(0_usize);
    let counting_policy = by_visibility_label(|_: &Visibility<String>| {
        evals.set(evals.get() + 1);
        true
    });

    let mut delivered = 0_usize;
    while replica.position().unwrap().sequence < 100 {
        let event = host
            .poll(
                replica.generation(),
                &scope,
                &1_u64,
                &counting_policy,
                replica.position().unwrap(),
            )
            .expect("chunked poll should succeed");
        let ApplyOutcome::DeltaApplied {
            applied_changes, ..
        } = replica.apply_event(event, &limits).unwrap()
        else {
            panic!("expected DeltaApplied");
        };
        delivered += applied_changes;
    }

    assert_eq!(delivered, 100, "all 100 publications should be delivered");
    assert_eq!(
        evals.get(),
        100,
        "100 bounded batch-1 polls must evaluate visibility 100 times (not 5,050)"
    );
}

#[test]
fn heartbeat_coalescing_preserves_remote_entries_under_server_authoritative_expiry() {
    let mut host = WatchHost::<TestSchema>::new(1, ClockDomain::UnixMillis);
    let allow_all = by_visibility_label(|_: &Visibility<String>| true);
    let scope = WatchScope::All;
    let view = host.view_token(&1_u64, &scope);
    let addr = PresenceAddress::new("alice".into(), "room-1".into(), Some(1));
    let key = PresenceEntryKey::new(addr.clone(), 1);

    assert_eq!(
        host.receive(
            PresenceUpdate::new(
                addr.clone(),
                1,
                Visibility::Public,
                Timestamp::new(10),
                Expiry::At(Timestamp::new(70)),
            )
            .set_availability(Availability::Available),
        ),
        PublishOutcome::Recorded(1)
    );

    let limits = WireLimits::default();
    let mut replica = RemoteReplica::<TestSchema>::new();
    let sub = replica.begin_request(&scope);
    let baseline = host.handle_request(&sub, &1_u64, &allow_all).unwrap();
    let _ = replica.apply_event(baseline, &limits).unwrap();

    // Publisher sends coalesced liveness heartbeats pushing server expiry far
    // beyond the baseline's original deadline (70) without advancing sequence.
    assert_eq!(
        host.receive(PresenceUpdate::new(
            addr.clone(),
            1,
            Visibility::Public,
            Timestamp::new(60),
            Expiry::At(Timestamp::new(120)),
        )),
        PublishOutcome::Refreshed
    );
    assert_eq!(
        host.receive(PresenceUpdate::new(
            addr,
            1,
            Visibility::Public,
            Timestamp::new(110),
            Expiry::At(Timestamp::new(170)),
        )),
        PublishOutcome::Refreshed
    );

    // Even after server time passes 120 (well past baseline expiry 70),
    // server.expire(120) removes nothing and the remote replica retains alice.
    assert_eq!(host.expire(Timestamp::new(120)), 0);
    let poll = host
        .poll(
            replica.generation(),
            &scope,
            &1_u64,
            &allow_all,
            replica.position().unwrap(),
        )
        .unwrap();
    assert_eq!(
        replica.apply_event(poll, &limits),
        Ok(ApplyOutcome::DeltaApplied {
            position: WatchPosition::new(1, view, 1),
            applied_changes: 0,
        }),
        "up-to-date poll during coalesced heartbeats should not count as duplicate"
    );
    assert_eq!(
        replica.stats().duplicates_ignored,
        0,
        "benign up-to-date poll must not increment duplicates_ignored"
    );
    assert!(
        replica.snapshot(&key).is_some(),
        "remote replica must not locally evict entry while server heartbeats coalesce"
    );

    // Once heartbeats stop and server expires at t=170, replica removes alice.
    assert_eq!(host.expire(Timestamp::new(170)), 1);
    let poll = host
        .poll(
            replica.generation(),
            &scope,
            &1_u64,
            &allow_all,
            replica.position().unwrap(),
        )
        .unwrap();
    assert_eq!(
        replica.apply_event(poll, &limits),
        Ok(ApplyOutcome::DeltaApplied {
            position: WatchPosition::new(1, view, 2),
            applied_changes: 1,
        })
    );
    assert!(
        replica.snapshot(&key).is_none(),
        "server-authoritative Expired change must remove alice on replica"
    );
}

#[test]
fn filtered_empty_delta_advances_cursor_past_compacted_invisible_traffic() {
    let mut host = WatchHost::<TestSchema>::new(3, ClockDomain::Logical);
    let public_only =
        by_visibility_label(|vis: &Visibility<String>| matches!(vis, Visibility::Public));
    let scope = WatchScope::Context("room-1".to_string());
    let view = host.view_token(&"pub", &scope);
    let limits = WireLimits::default();

    let mut replica = RemoteReplica::<TestSchema>::new();
    let sub = replica.begin_request(&scope);
    let baseline = host.handle_request(&sub, &"pub", &public_only).unwrap();
    let _ = replica.apply_event(baseline, &limits).unwrap();

    // Publish 3 private entries (invisible to public_only) and 1 out-of-scope public entry.
    for i in 1..=3_u64 {
        let _ = host.receive(PresenceUpdate::new(
            PresenceAddress::new("secret".into(), "room-1".into(), Some(i)),
            i,
            Visibility::Private,
            Timestamp::new(i),
            Expiry::Never,
        ));
    }
    let _ = host.receive(PresenceUpdate::new(
        PresenceAddress::new("other".into(), "room-2".into(), Some(9)),
        9,
        Visibility::Public,
        Timestamp::new(4),
        Expiry::Never,
    ));

    // Empty filtered poll advances replica cursor from 0 to 4.
    let delta = host
        .poll(
            replica.generation(),
            &scope,
            &"pub",
            &public_only,
            replica.position().unwrap(),
        )
        .unwrap();
    assert_eq!(
        replica.apply_event(delta, &limits),
        Ok(ApplyOutcome::DeltaApplied {
            position: WatchPosition::new(3, view, 4),
            applied_changes: 0,
        })
    );

    // Compaction through 4 does NOT cause a spurious gap for this watcher.
    assert_eq!(host.compact_changes_through(4), 4);
    let _ = host.receive(PresenceUpdate::new(
        PresenceAddress::new("alice".into(), "room-1".into(), Some(10)),
        10,
        Visibility::Public,
        Timestamp::new(5),
        Expiry::Never,
    ));
    let next = host
        .poll(
            replica.generation(),
            &scope,
            &"pub",
            &public_only,
            replica.position().unwrap(),
        )
        .unwrap();
    assert_eq!(
        replica.apply_event(next, &limits),
        Ok(ApplyOutcome::DeltaApplied {
            position: WatchPosition::new(3, view, 5),
            applied_changes: 1,
        }),
        "watcher that advanced past invisible traffic must continue incrementally after compaction"
    );
}

#[test]
fn bounded_batch_chunking_catches_up_without_dropping_changes() {
    let limits = WireLimits {
        max_changes_per_batch: 2,
        ..WireLimits::default()
    };
    let mut host = WatchHost::<TestSchema>::new(5, ClockDomain::Logical).with_limits(limits);
    let public_only =
        by_visibility_label(|vis: &Visibility<String>| matches!(vis, Visibility::Public));
    let scope = WatchScope::All;
    let view = host.view_token(&"pub", &scope);

    let mut replica = RemoteReplica::<TestSchema>::new();
    let sub = replica.begin_request(&scope);
    let baseline = host.handle_request(&sub, &"pub", &public_only).unwrap();
    let _ = replica.apply_event(baseline, &limits).unwrap();

    // 3 visible changes + 2 trailing invisible changes (sequences 1..=5).
    for i in 1..=3_u64 {
        let _ = host.receive(PresenceUpdate::new(
            PresenceAddress::new("user".into(), "room".into(), Some(i)),
            i,
            Visibility::Public,
            Timestamp::new(i),
            Expiry::Never,
        ));
    }
    for i in 4..=5_u64 {
        let _ = host.receive(PresenceUpdate::new(
            PresenceAddress::new("hidden".into(), "room".into(), Some(i)),
            i,
            Visibility::Private,
            Timestamp::new(i),
            Expiry::Never,
        ));
    }

    // First chunk delivers 2 of 3 visible changes and stops at seq 2.
    let chunk1 = host
        .poll(
            replica.generation(),
            &scope,
            &"pub",
            &public_only,
            replica.position().unwrap(),
        )
        .unwrap();
    assert_eq!(
        replica.apply_event(chunk1, &limits),
        Ok(ApplyOutcome::DeltaApplied {
            position: WatchPosition::new(5, view, 2),
            applied_changes: 2,
        })
    );

    // Second chunk delivers the 3rd visible change and advances past invisible 4..=5.
    let chunk2 = host
        .poll(
            replica.generation(),
            &scope,
            &"pub",
            &public_only,
            replica.position().unwrap(),
        )
        .unwrap();
    assert_eq!(
        replica.apply_event(chunk2, &limits),
        Ok(ApplyOutcome::DeltaApplied {
            position: WatchPosition::new(5, view, 5),
            applied_changes: 1,
        })
    );
    assert_eq!(replica.len(), 3, "all 3 visible entries should be mirrored");
}

#[test]
fn duplicate_and_overlapping_retry_deliveries_are_idempotent() {
    let mut host = WatchHost::<TestSchema>::new(9, ClockDomain::Logical);
    let allow_all = by_visibility_label(|_: &Visibility<String>| true);
    let scope = WatchScope::All;
    let view = host.view_token(&1_u64, &scope);
    let limits = WireLimits::default();

    let mut replica = RemoteReplica::<TestSchema>::new();
    let sub = replica.begin_request(&scope);
    let baseline = host.handle_request(&sub, &1_u64, &allow_all).unwrap();
    let _ = replica.apply_event(baseline, &limits).unwrap();

    let addr = PresenceAddress::new("alice".into(), "room".into(), Some(1));
    let _ = host.receive(
        PresenceUpdate::new(
            addr.clone(),
            1,
            Visibility::Public,
            Timestamp::new(1),
            Expiry::Never,
        )
        .set_activity(Activity::Observing),
    );
    let batch_0_1 = host
        .poll(
            replica.generation(),
            &scope,
            &1_u64,
            &allow_all,
            WatchPosition::new(9, view, 0),
        )
        .unwrap();

    assert_eq!(
        replica.apply_event(batch_0_1.clone(), &limits),
        Ok(ApplyOutcome::DeltaApplied {
            position: WatchPosition::new(9, view, 1),
            applied_changes: 1,
        })
    );
    // Exact duplicate redelivery of batch 0->1.
    assert_eq!(
        replica.apply_event(batch_0_1, &limits),
        Ok(ApplyOutcome::DuplicateIgnored),
        "redelivered batch must be ignored idempotently"
    );
    assert_eq!(replica.stats().duplicates_ignored, 1);

    // Second change arrives; simulate a transport retry that resends 0->2.
    let _ = host.receive(
        PresenceUpdate::new(
            addr.clone(),
            1,
            Visibility::Public,
            Timestamp::new(2),
            Expiry::Never,
        )
        .set_activity(Activity::Editing),
    );
    let overlapping_0_2 = host
        .poll(
            replica.generation(),
            &scope,
            &1_u64,
            &allow_all,
            WatchPosition::new(9, view, 0),
        )
        .unwrap();
    assert_eq!(
        replica.apply_event(overlapping_0_2, &limits),
        Ok(ApplyOutcome::DeltaApplied {
            position: WatchPosition::new(9, view, 2),
            applied_changes: 1,
        }),
        "overlapping retry should apply only changes beyond current.sequence"
    );
    assert_eq!(
        replica
            .snapshot(&PresenceEntryKey::new(addr, 1))
            .unwrap()
            .activity(),
        Some(Activity::Editing)
    );

    // Unanchored delta before baseline returns DeltaBeforeBaseline.
    let mut fresh = RemoteReplica::<TestSchema>::new();
    let empty_batch = WireDeltaBatch::new(
        0,
        WatchPosition::new(9, view, 0),
        WatchPosition::new(9, view, 0),
        Vec::new(),
    );
    assert_eq!(
        fresh.apply_event(WireWatchEvent::Delta(empty_batch), &limits),
        Err(ReplicaError::DeltaBeforeBaseline)
    );
}

#[test]
fn server_restart_epoch_mismatch_and_future_cursor_trigger_resync() {
    let allow_all = by_visibility_label(|_: &Visibility<String>| true);
    let scope = WatchScope::All;
    let limits = WireLimits::default();

    let mut host_v1 = WatchHost::<TestSchema>::new(100, ClockDomain::UnixMillis);
    let _ = host_v1.receive(PresenceUpdate::new(
        PresenceAddress::new("alice".into(), "room".into(), Some(1)),
        1,
        Visibility::Public,
        Timestamp::new(10),
        Expiry::Never,
    ));

    let mut replica = RemoteReplica::<TestSchema>::new();
    let sub = replica.begin_request(&scope);
    let _ = replica
        .apply_event(
            host_v1.handle_request(&sub, &1_u64, &allow_all).unwrap(),
            &limits,
        )
        .unwrap();
    assert_eq!(replica.len(), 1);

    // Server restarts with a new epoch (101) and empty state (sequence 0).
    let host_v2 = WatchHost::<TestSchema>::new(101, ClockDomain::UnixMillis);
    let resume_req = replica.begin_request(&scope);
    let event = host_v2
        .handle_request(&resume_req, &1_u64, &allow_all)
        .expect("resume against restarted server should return ResyncRequired");

    assert_eq!(
        replica.apply_event(event, &limits),
        Ok(ApplyOutcome::ResyncRequired(ResyncReason::EpochMismatch {
            requested_epoch: 100,
            current_epoch: 101,
        }))
    );
    assert!(
        replica.is_empty(),
        "stale entries from prior epoch must be cleared on resync"
    );
    assert!(
        matches!(
            replica.begin_request(&scope),
            WireWatchRequest::Subscribe { .. }
        ),
        "replica in NeedsResync must emit Subscribe next"
    );

    // Bogus future cursor within the same epoch and view also triggers RetainedGap resync.
    let v2_view = host_v2.view_token(&1_u64, &scope);
    let future_poll = host_v2
        .poll(
            1,
            &scope,
            &1_u64,
            &allow_all,
            WatchPosition::new(101, v2_view, 999),
        )
        .unwrap();
    assert!(
        matches!(
            future_poll,
            WireWatchEvent::ResyncRequired {
                reason: ResyncReason::RetainedGap {
                    requested_since: 999,
                    retained_floor: 0,
                    last_sequence: 0,
                },
                ..
            }
        ),
        "future sequence ahead of server tail must require resync"
    );
}

#[test]
fn bounded_watch_queue_handles_slow_consumer_overflow_and_recovery() {
    let mut queue = BoundedWatchQueue::<TestSchema>::new(2);
    let view = ViewToken::new(7);
    let d1 = WireWatchEvent::Delta(WireDeltaBatch::new(
        1,
        WatchPosition::new(1, view, 0),
        WatchPosition::new(1, view, 1),
        Vec::new(),
    ));
    let d2 = WireWatchEvent::Delta(WireDeltaBatch::new(
        1,
        WatchPosition::new(1, view, 1),
        WatchPosition::new(1, view, 2),
        Vec::new(),
    ));
    let d3 = WireWatchEvent::Delta(WireDeltaBatch::new(
        1,
        WatchPosition::new(1, view, 2),
        WatchPosition::new(1, view, 3),
        Vec::new(),
    ));
    let d4 = WireWatchEvent::Delta(WireDeltaBatch::new(
        1,
        WatchPosition::new(1, view, 3),
        WatchPosition::new(1, view, 4),
        Vec::new(),
    ));

    assert_eq!(queue.push(d1), QueuePushOutcome::Enqueued);
    assert_eq!(queue.push(d2), QueuePushOutcome::Enqueued);
    assert_eq!(
        queue.push(d3),
        QueuePushOutcome::Overflowed,
        "3rd event into capacity-2 queue must overflow"
    );
    assert_eq!(queue.len(), 0, "stale buffered deltas must be dropped");
    assert!(queue.is_overflowed());

    // Additional deltas while overflowed only advance latest_position.
    assert_eq!(queue.push(d4), QueuePushOutcome::Overflowed);

    // Pop emits a single SlowConsumer ResyncRequired at generation 1, position (1, view, 4).
    assert_eq!(
        queue.pop(),
        Some(WireWatchEvent::ResyncRequired {
            generation: 1,
            reason: ResyncReason::SlowConsumer,
            current_position: WatchPosition::new(1, view, 4),
        })
    );
    // Further deltas remain suppressed until a replacement Baseline arrives.
    let d5 = WireWatchEvent::Delta(WireDeltaBatch::new(
        1,
        WatchPosition::new(1, view, 4),
        WatchPosition::new(1, view, 5),
        Vec::new(),
    ));
    assert_eq!(queue.push(d5), QueuePushOutcome::Overflowed);
    assert_eq!(queue.pop(), None);

    // Fresh baseline resets overflow and resumes normal delivery.
    let host = WatchHost::<TestSchema>::new(1, ClockDomain::Logical);
    let allow_all = by_visibility_label(|_: &Visibility<String>| true);
    let baseline = WireWatchEvent::Baseline(
        host.baseline(2, &WatchScope::All, &1_u64, &allow_all)
            .unwrap(),
    );
    assert_eq!(queue.push(baseline.clone()), QueuePushOutcome::Enqueued);
    assert!(!queue.is_overflowed());
    assert_eq!(queue.pop(), Some(baseline));
}

#[derive(Debug)]
struct MockTransport {
    sent_requests: Vec<WireWatchRequest<TestSchema>>,
    incoming: VecDeque<Option<WireWatchEvent<TestSchema>>>,
}

impl MockTransport {
    fn new(events: impl IntoIterator<Item = Option<WireWatchEvent<TestSchema>>>) -> Self {
        Self {
            sent_requests: Vec::new(),
            incoming: events.into_iter().collect(),
        }
    }
}

impl WatchTransport<TestSchema> for MockTransport {
    type Error = &'static str;

    async fn send_request(
        &mut self,
        request: WireWatchRequest<TestSchema>,
    ) -> Result<(), Self::Error> {
        self.sent_requests.push(request);
        Ok(())
    }

    async fn next_event(&mut self) -> Result<Option<WireWatchEvent<TestSchema>>, Self::Error> {
        Ok(self.incoming.pop_front().flatten())
    }
}

#[test]
fn async_watcher_drives_subscribe_delta_disconnect_resume_gap_and_resync() {
    let mut host = WatchHost::<TestSchema>::new(11, ClockDomain::UnixMillis);
    let allow_all = by_visibility_label(|_: &Visibility<String>| true);
    let scope = WatchScope::Context("room-1".to_string());
    let observer_view = ("client-1", 1_u64);
    let view = host.view_token(&observer_view, &scope);
    let limits = WireLimits::default();

    let addr_1 = PresenceAddress::new("alice".into(), "room-1".into(), Some(1));
    let addr_2 = PresenceAddress::new("bob".into(), "room-1".into(), Some(2));
    let _ = host.receive(PresenceUpdate::new(
        addr_1.clone(),
        1,
        Visibility::Public,
        Timestamp::new(10),
        Expiry::Never,
    ));

    // Connection 1 uses generation 1.
    let baseline_1 = WireWatchEvent::Baseline(
        host.baseline(1, &scope, &observer_view, &allow_all)
            .unwrap(),
    );

    let _ = host.receive(PresenceUpdate::new(
        addr_2,
        2,
        Visibility::Public,
        Timestamp::new(20),
        Expiry::Never,
    ));
    let delta_1 = host
        .poll(
            1,
            &scope,
            &observer_view,
            &allow_all,
            WatchPosition::new(11, view, 1),
        )
        .unwrap();

    // First connection: delivers Baseline, Delta, then disconnects (None).
    let transport_1 = MockTransport::new([Some(baseline_1), Some(delta_1), None]);
    let mut watcher = AsyncWatcher::new(transport_1, scope.clone(), limits);

    assert_eq!(
        block_on_ready(watcher.step()),
        Ok(WatchStepOutcome::BaselineApplied {
            position: WatchPosition::new(11, view, 1),
            snapshot_count: 1,
        })
    );
    assert_eq!(
        block_on_ready(watcher.step()),
        Ok(WatchStepOutcome::DeltaApplied {
            position: WatchPosition::new(11, view, 2),
            applied_changes: 1,
        })
    );
    assert_eq!(
        block_on_ready(watcher.step()),
        Ok(WatchStepOutcome::StreamClosed)
    );
    assert_eq!(
        watcher.transport().sent_requests.len(),
        1,
        "initial connection should have sent exactly one Subscribe"
    );
    assert!(matches!(
        watcher.transport().sent_requests[0],
        WireWatchRequest::Subscribe { generation: 1, .. }
    ));

    // While disconnected, server receives another update and compacts past seq 2.
    let _ = host.receive(
        PresenceUpdate::new(
            addr_1,
            1,
            Visibility::Public,
            Timestamp::new(30),
            Expiry::Never,
        )
        .set_activity(Activity::Presenting),
    );
    let _ = host.compact_changes_through(3);

    // Reconnect sends Resume with generation 2 -> server replies RetainedGap(gen 2) ->
    // replica invalidates (bumps expected_generation to 3) -> next step calls begin_request
    // (bumps generation to 4) and sends Subscribe(gen 4) -> server replies Baseline(gen 4).
    let gap_event = host
        .poll(
            2,
            &scope,
            &observer_view,
            &allow_all,
            WatchPosition::new(11, view, 2),
        )
        .unwrap();
    let replacement_baseline = WireWatchEvent::Baseline(
        host.baseline(4, &scope, &observer_view, &allow_all)
            .unwrap(),
    );

    let transport_2 = MockTransport::new([Some(gap_event), Some(replacement_baseline)]);
    let _old = watcher.replace_transport(transport_2);

    assert!(matches!(
        block_on_ready(watcher.step()),
        Ok(WatchStepOutcome::ResyncRequired(
            ResyncReason::RetainedGap { .. }
        ))
    ));
    assert!(
        matches!(watcher.replica().state(), ReplicaState::NeedsResync(..)),
        "replica must enter NeedsResync after gap"
    );
    assert!(
        watcher.replica().is_empty(),
        "replica must clear stale entries while awaiting replacement baseline"
    );

    assert_eq!(
        block_on_ready(watcher.step()),
        Ok(WatchStepOutcome::BaselineApplied {
            position: WatchPosition::new(11, view, 3),
            snapshot_count: 2,
        })
    );
    assert_eq!(
        watcher.transport().sent_requests.len(),
        2,
        "reconnected transport should have sent Resume followed by automatic Subscribe"
    );
    assert!(matches!(
        watcher.transport().sent_requests[0],
        WireWatchRequest::Resume {
            generation: 2,
            position: WatchPosition {
                epoch: 11,
                sequence: 2,
                ..
            },
            ..
        }
    ));
    assert!(matches!(
        watcher.transport().sent_requests[1],
        WireWatchRequest::Subscribe { generation: 4, .. }
    ));
    assert_eq!(
        watcher
            .replica()
            .snapshots_for_subject(&"bob".to_string())
            .len(),
        1,
        "replacement baseline must contain bob"
    );

    // Changing scope explicitly invalidates the baseline and forces Subscribe.
    watcher.set_scope(WatchScope::Subject("alice".to_string()));
    assert_eq!(
        watcher.replica().state(),
        ReplicaState::NeedsResync(ResyncReason::ScopeOrPolicyChanged)
    );
    assert!(watcher.replica().is_empty());

    // Host authorization invalidation helper produces ScopeOrPolicyChanged.
    let inv = host.invalidate_session(4, &scope, &observer_view);
    assert_eq!(
        inv,
        WireWatchEvent::ResyncRequired {
            generation: 4,
            reason: ResyncReason::ScopeOrPolicyChanged,
            current_position: WatchPosition::new(11, view, 3),
        }
    );
}

#[test]
fn same_generation_baseline_cannot_switch_bound_epoch_or_view() {
    let mut host = WatchHost::<TestSchema>::new(50, ClockDomain::Logical);
    let older_epoch_host = WatchHost::<TestSchema>::new(49, ClockDomain::Logical);
    let allow_all = by_visibility_label(|_: &Visibility<String>| true);
    let public_only =
        by_visibility_label(|vis: &Visibility<String>| matches!(vis, Visibility::Public));
    let scope = WatchScope::All;
    let limits = WireLimits::default();

    let _ = host.receive(PresenceUpdate::new(
        PresenceAddress::new("alice".into(), "room".into(), Some(1)),
        1,
        Visibility::Public,
        Timestamp::new(10),
        Expiry::Never,
    ));
    let _ = host.receive(PresenceUpdate::new(
        PresenceAddress::new("bob".into(), "room".into(), Some(2)),
        2,
        Visibility::Private,
        Timestamp::new(11),
        Expiry::Never,
    ));

    let mut replica = RemoteReplica::<TestSchema>::new();
    let req = replica.begin_request(&scope); // generation 1

    // Same subscription request processed under two successive policy revisions
    // and an older epoch, delivered out of order.
    let restricted_baseline = host
        .handle_request(&req, &("viewer", 2_u64), &public_only)
        .unwrap();
    let delayed_broader_baseline = host
        .handle_request(&req, &("viewer", 1_u64), &allow_all)
        .unwrap();
    let older_epoch_baseline = older_epoch_host
        .handle_request(&req, &("viewer", 2_u64), &public_only)
        .unwrap();

    // 1. Current restricted baseline binds generation 1 to (epoch=50, view=restricted).
    assert_eq!(
        replica.apply_event(restricted_baseline, &limits),
        Ok(ApplyOutcome::BaselineApplied {
            position: host.position_for(&("viewer", 2_u64), &scope),
            snapshot_count: 1,
        })
    );
    assert_eq!(replica.len(), 1);

    // 2. Delayed same-generation broader baseline must be ignored (cannot switch view).
    assert_eq!(
        replica.apply_event(delayed_broader_baseline, &limits),
        Ok(ApplyOutcome::StaleEventIgnored),
        "same-generation baseline with a different view token must be ignored"
    );
    assert_eq!(
        replica.len(),
        1,
        "delayed broader baseline must not replace restricted replica"
    );

    // 3. Same-generation baseline from an older epoch must be ignored (cannot switch epoch).
    assert_eq!(
        replica.apply_event(older_epoch_baseline, &limits),
        Ok(ApplyOutcome::StaleEventIgnored),
        "same-generation baseline with a different epoch must be ignored"
    );
    assert_eq!(
        replica.len(),
        1,
        "older-epoch baseline on same generation must not wipe synced replica"
    );

    // 4. Explicit resync + fresh subscription generation cleanly binds a new epoch/view.
    let new_epoch_host = WatchHost::<TestSchema>::new(51, ClockDomain::Logical);
    replica.invalidate(ResyncReason::EpochMismatch {
        requested_epoch: 50,
        current_epoch: 51,
    });
    let fresh_req = replica.begin_request(&scope);
    let fresh_base = new_epoch_host
        .handle_request(&fresh_req, &("viewer", 2_u64), &public_only)
        .unwrap();
    assert_eq!(
        replica.apply_event(fresh_base, &limits),
        Ok(ApplyOutcome::BaselineApplied {
            position: new_epoch_host.position_for(&("viewer", 2_u64), &scope),
            snapshot_count: 0,
        }),
        "explicit resync and fresh generation must permit binding a new epoch"
    );
}

#[test]
fn bounded_watch_queue_rejects_stale_generations_duplicate_baselines_and_delayed_resyncs() {
    let mut host = WatchHost::<TestSchema>::new(1, ClockDomain::Logical);
    let allow_all = by_visibility_label(|_: &Visibility<String>| true);
    let scope = WatchScope::All;
    let view = host.view_token(&1_u64, &scope);

    let _ = host.receive(PresenceUpdate::new(
        PresenceAddress::new("alice".into(), "room".into(), Some(1)),
        1,
        Visibility::Public,
        Timestamp::new(1),
        Expiry::Never,
    ));
    let gen1_base = WireWatchEvent::Baseline(host.baseline(1, &scope, &1_u64, &allow_all).unwrap());

    let _ = host.receive(PresenceUpdate::new(
        PresenceAddress::new("bob".into(), "room".into(), Some(2)),
        2,
        Visibility::Public,
        Timestamp::new(2),
        Expiry::Never,
    ));
    let gen1_delta = host
        .poll(
            1,
            &scope,
            &1_u64,
            &allow_all,
            WatchPosition::new(1, view, 1),
        )
        .unwrap();
    let gen4_base = WireWatchEvent::Baseline(host.baseline(4, &scope, &1_u64, &allow_all).unwrap());

    // Case 1: Generation-4 replacement baseline is queued, then delayed
    // generation-1 baseline and generation-1 ResyncRequired arrive -> both ignored,
    // generation-4 baseline remains intact.
    let mut q1 = BoundedWatchQueue::<TestSchema>::new(4);
    assert_eq!(q1.push(gen4_base.clone()), QueuePushOutcome::Enqueued);
    assert_eq!(
        q1.push(gen1_base.clone()),
        QueuePushOutcome::StaleIgnored,
        "delayed baseline from generation 1 must not clobber queued generation 4 baseline"
    );
    assert_eq!(
        q1.push(WireWatchEvent::ResyncRequired {
            generation: 1,
            reason: ResyncReason::ScopeOrPolicyChanged,
            current_position: WatchPosition::new(1, view, 2),
        }),
        QueuePushOutcome::StaleIgnored,
        "delayed ResyncRequired from generation 1 must not clobber queued generation 4 baseline"
    );
    assert_eq!(q1.stale_events_ignored(), 2);
    assert_eq!(
        q1.pop(),
        Some(gen4_base),
        "generation 4 replacement baseline must still be delivered"
    );

    // Case 2: Current generation-1 delta is queued, then a duplicate/earlier
    // generation-1 baseline arrives -> ignored, delta is NOT discarded.
    let mut q2 = BoundedWatchQueue::<TestSchema>::new(4);
    assert_eq!(q2.push(gen1_delta.clone()), QueuePushOutcome::Enqueued);
    assert_eq!(
        q2.push(gen1_base),
        QueuePushOutcome::StaleIgnored,
        "duplicate or older same-generation baseline must not discard queued delta"
    );
    assert_eq!(
        q2.pop(),
        Some(gen1_delta),
        "queued delta must remain intact after stale baseline push"
    );
    assert_eq!(q2.pop(), None);
}

#[test]
fn delayed_same_generation_baseline_cannot_cancel_pending_policy_change_resync() {
    let mut host = WatchHost::<TestSchema>::new(30, ClockDomain::UnixMillis);
    let allow_all = by_visibility_label(|_: &Visibility<String>| true);
    let public_only =
        by_visibility_label(|vis: &Visibility<String>| matches!(vis, Visibility::Public));
    let scope = WatchScope::Context("room-1".to_string());
    let limits = WireLimits::default();

    let _ = host.receive(PresenceUpdate::new(
        PresenceAddress::new("alice".into(), "room-1".into(), Some(1)),
        1,
        Visibility::Public,
        Timestamp::new(10),
        Expiry::Never,
    ));
    let _ = host.receive(PresenceUpdate::new(
        PresenceAddress::new("bob".into(), "room-1".into(), Some(2)),
        2,
        Visibility::Private,
        Timestamp::new(11),
        Expiry::Never,
    ));

    let mut queue = BoundedWatchQueue::<TestSchema>::new(4);
    let mut replica = RemoteReplica::<TestSchema>::new();

    // 1. Subscribe with permission to see 2 entries (generation 1).
    let sub1 = replica.begin_request(&scope);
    let orig_baseline = host
        .handle_request(&sub1, &("viewer", 1_u64), &allow_all)
        .unwrap();
    assert_eq!(
        queue.push(orig_baseline.clone()),
        QueuePushOutcome::Enqueued
    );
    let first_event = queue.pop().expect("initial baseline should pop");
    let _ = replica.apply_event(first_event, &limits).unwrap();
    assert_eq!(replica.len(), 2, "broader baseline sees 2 entries");

    // 2. Permissions narrow; server enqueues ScopeOrPolicyChanged for generation 1.
    let resync_event = host.invalidate_session(sub1.generation(), &scope, &("viewer", 2_u64));
    assert_eq!(queue.push(resync_event), QueuePushOutcome::Enqueued);
    assert!(queue.is_overflowed(), "generation 1 is now invalidated");

    // 3. Delayed duplicate of generation-1 baseline arrives -> MUST be ignored,
    // NEVER replacing the pending ScopeOrPolicyChanged resync!
    assert_eq!(
        queue.push(orig_baseline),
        QueuePushOutcome::StaleIgnored,
        "delayed baseline from invalidated generation must not cancel pending ResyncRequired"
    );

    // 4. Drain queue: replica receives ScopeOrPolicyChanged, clears entries,
    // and requests a fresh generation baseline.
    let pending = queue
        .pop()
        .expect("pending ScopeOrPolicyChanged must still be queued");
    assert_eq!(
        replica.apply_event(pending, &limits),
        Ok(ApplyOutcome::ResyncRequired(
            ResyncReason::ScopeOrPolicyChanged
        ))
    );
    assert!(replica.is_empty(), "revoked private entry must be cleared");

    // 5. Fresh subscription (strictly newer generation) resumes normal delivery
    // with the narrowed 1-entry baseline.
    let sub2 = replica.begin_request(&scope);
    assert!(sub2.generation() > sub1.generation());
    let narrowed_baseline = host
        .handle_request(&sub2, &("viewer", 2_u64), &public_only)
        .unwrap();
    assert_eq!(
        queue.push(narrowed_baseline),
        QueuePushOutcome::Enqueued,
        "strictly newer generation baseline must resume queue delivery"
    );
    assert!(!queue.is_overflowed());

    let recovered = queue.pop().expect("narrowed baseline should pop");
    assert_eq!(
        replica.apply_event(recovered, &limits),
        Ok(ApplyOutcome::BaselineApplied {
            position: host.position_for(&("viewer", 2_u64), &scope),
            snapshot_count: 1,
        })
    );
    assert_eq!(
        replica.len(),
        1,
        "recovered replica must hold only the 1 authorized entry"
    );
}

#[test]
fn synchronized_replicas_materialize_identical_facet_order_across_coalesced_heartbeats() {
    // Regression test for Must-fix #1: two synchronized replicas observing
    // different heartbeat histories must materialize identical canonical facet
    // ordering so `PresenceSnapshot::PartialEq` agrees across replicas and store.
    let limits = WireLimits::default();
    let mut host =
        WatchHost::<TestSchema>::new(1, ClockDomain::MonotonicMillis).with_limits(limits);
    let scope = WatchScope::Context("room-1".into());
    let allow_all = by_visibility_label(|_: &Visibility<String>| true);

    // 1. Publish entry with Availability only.
    let addr = PresenceAddress::new("alice".into(), "room-1".into(), Some(1));
    assert_eq!(
        host.try_receive(
            PresenceUpdate::new(
                addr.clone(),
                1_u64,
                Visibility::Public,
                Timestamp::new(10),
                Expiry::At(Timestamp::new(110)),
            )
            .set_availability(Availability::Available),
        ),
        Ok(PublishOutcome::Recorded(1))
    );

    // 2. Subscribe replica A (sees [Availability]).
    let mut replica_a = RemoteReplica::<TestSchema>::new();
    let sub_a = replica_a.begin_request(&scope);
    let base_a = host
        .handle_request(&sub_a, &("a", 1_u64), &allow_all)
        .unwrap();
    let _ = replica_a.apply_event(base_a, &limits).unwrap();

    // 3. Publish coalesced heartbeat introducing LastSeen (not sent to replica A).
    assert_eq!(
        host.try_receive(
            PresenceUpdate::new(
                addr.clone(),
                1_u64,
                Visibility::Public,
                Timestamp::new(20),
                Expiry::At(Timestamp::new(120)),
            )
            .set_last_seen(Timestamp::new(20)),
        ),
        Ok(PublishOutcome::Refreshed)
    );

    // 4. Subscribe replica B (sees [Availability, LastSeen]).
    let mut replica_b = RemoteReplica::<TestSchema>::new();
    let sub_b = replica_b.begin_request(&scope);
    let base_b = host
        .handle_request(&sub_b, &("b", 1_u64), &allow_all)
        .unwrap();
    let _ = replica_b.apply_event(base_b, &limits).unwrap();

    // 5. Publish semantic update adding Activity followed by LastSeen.
    assert_eq!(
        host.try_receive(
            PresenceUpdate::new(
                addr,
                1_u64,
                Visibility::Public,
                Timestamp::new(30),
                Expiry::At(Timestamp::new(130)),
            )
            .set_activity(Activity::Editing)
            .set_last_seen(Timestamp::new(30)),
        ),
        Ok(PublishOutcome::Recorded(2))
    );

    // 6. Synchronize both replicas to seq #2.
    let delta_a = host
        .poll(
            replica_a.generation(),
            &scope,
            &("a", 1_u64),
            &allow_all,
            replica_a.position().unwrap(),
        )
        .unwrap();
    let delta_b = host
        .poll(
            replica_b.generation(),
            &scope,
            &("b", 1_u64),
            &allow_all,
            replica_b.position().unwrap(),
        )
        .unwrap();
    let _ = replica_a.apply_event(delta_a, &limits).unwrap();
    let _ = replica_b.apply_event(delta_b, &limits).unwrap();

    let store_snaps = host.server().store().snapshots_in_context(&"room-1".into());
    assert_eq!(
        replica_a.snapshots(),
        replica_b.snapshots(),
        "synchronized replicas must have equal snapshots regardless of heartbeat history"
    );
    assert_eq!(
        replica_a.snapshots(),
        store_snaps,
        "both replicas must match authoritative store snapshot ordering"
    );
}

#[test]
fn missed_delta_batch_reports_sequence_discontinuity_not_invented_retained_gap() {
    // Regression test for Must-fix #2: dropping a batch in transit must emit
    // `ResyncReason::SequenceDiscontinuity` with exact local/received positions
    // rather than fabricating server `retained_floor` / `last_sequence` fields.
    let limits = WireLimits {
        max_changes_per_batch: 1,
        ..WireLimits::default()
    };
    let mut host =
        WatchHost::<TestSchema>::new(7, ClockDomain::MonotonicMillis).with_limits(limits);
    let scope = WatchScope::Context("room-1".into());
    let view_key = ("bob", 1_u64);
    let allow_all = by_visibility_label(|_: &Visibility<String>| true);

    let mut replica = RemoteReplica::<TestSchema>::new();
    let sub = replica.begin_request(&scope);
    let base = host.handle_request(&sub, &view_key, &allow_all).unwrap();
    let _ = replica.apply_event(base, &limits).unwrap();
    let pos0 = replica.position().unwrap();
    assert_eq!(pos0.sequence, 0);

    // Publish 3 updates without compacting anything (retained_floor == 0, last == 3).
    for i in 1..=3_u64 {
        let _ = host
            .try_receive(
                PresenceUpdate::new(
                    PresenceAddress::new("alice".into(), "room-1".into(), Some(i)),
                    1_u64,
                    Visibility::Public,
                    Timestamp::new(i * 10),
                    Expiry::Never,
                )
                .set_activity(Activity::Editing),
            )
            .unwrap();
    }
    assert_eq!(host.server().retained_floor_sequence(), 0);
    assert_eq!(host.server().last_sequence(), 3);

    // Poll batch 0->1 (dropped in transit) and batch 1->2 (delivered to replica).
    let batch1 = host
        .poll(replica.generation(), &scope, &view_key, &allow_all, pos0)
        .unwrap();
    let pos1 = match batch1 {
        WireWatchEvent::Delta(ref b) => b.to,
        other => panic!("expected Delta 0->1, got {other:?}"),
    };
    let batch2 = host
        .poll(replica.generation(), &scope, &view_key, &allow_all, pos1)
        .unwrap();

    // Replica at sequence 0 receives batch 1->2 -> must report SequenceDiscontinuity.
    assert_eq!(
        replica.apply_event(batch2, &limits),
        Ok(ApplyOutcome::ResyncRequired(
            ResyncReason::SequenceDiscontinuity {
                expected_sequence: 0,
                received_from: 1,
                received_to: 2,
            }
        )),
        "missed batch must report SequenceDiscontinuity, not fabricated server RetainedGap"
    );

    // Recovery via fresh Subscribe succeeds cleanly.
    let resub = replica.begin_request(&scope);
    let rebuilt = host.handle_request(&resub, &view_key, &allow_all).unwrap();
    assert_eq!(
        replica.apply_event(rebuilt, &limits),
        Ok(ApplyOutcome::BaselineApplied {
            position: host.position_for(&view_key, &scope),
            snapshot_count: 3,
        })
    );
}

#[test]
fn watch_host_try_receive_prevents_unresynchronizable_store_state() {
    // Regression test for Should-fix #3: `WatchHost::try_receive` rejects
    // updates whose resulting materialized state would violate `WireLimits`.
    let limits = WireLimits {
        max_facets_per_snapshot: 1,
        max_snapshots_per_baseline: 2,
        max_changes_per_update: 2,
        ..WireLimits::default()
    };
    let mut host =
        WatchHost::<TestSchema>::new(1, ClockDomain::MonotonicMillis).with_limits(limits);
    let scope = WatchScope::All;
    let view_key = ("viewer", 1_u64);
    let allow_all = by_visibility_label(|_: &Visibility<String>| true);

    let addr1 = PresenceAddress::new("alice".into(), "room-1".into(), Some(1));
    assert_eq!(
        host.try_receive(
            PresenceUpdate::new(
                addr1.clone(),
                1_u64,
                Visibility::Public,
                Timestamp::new(10),
                Expiry::Never,
            )
            .set_availability(Availability::Available),
        ),
        Ok(PublishOutcome::Recorded(1))
    );

    // Adding a second distinct facet would make materialized facets = 2 > 1.
    assert_eq!(
        host.try_receive(
            PresenceUpdate::new(
                addr1.clone(),
                1_u64,
                Visibility::Public,
                Timestamp::new(20),
                Expiry::Never,
            )
            .set_activity(Activity::Editing),
        ),
        Err(WireError::LimitExceeded {
            kind: WireLimitKind::FacetsPerSnapshot,
            actual: 2,
            max: 1,
        }),
        "second facet on same entry must be rejected before mutating store"
    );

    // Replacing by clearing Availability and setting Activity in one update
    // keeps final materialized facet count at 1 and succeeds.
    assert_eq!(
        host.try_receive(
            PresenceUpdate::new(
                addr1.clone(),
                1_u64,
                Visibility::Public,
                Timestamp::new(25),
                Expiry::Never,
            )
            .clear_availability()
            .set_activity(Activity::Editing),
        ),
        Ok(PublishOutcome::Recorded(2))
    );

    // Stale update is ignored cleanly without tripping facet count limits.
    assert_eq!(
        host.try_receive(
            PresenceUpdate::new(
                addr1,
                1_u64,
                Visibility::Public,
                Timestamp::new(5),
                Expiry::Never,
            )
            .set_availability(Availability::Busy),
        ),
        Ok(PublishOutcome::IgnoredStale)
    );

    // Second distinct entry fits within max_snapshots_per_baseline = 2; third is rejected.
    assert_eq!(
        host.try_receive(PresenceUpdate::new(
            PresenceAddress::new("bob".into(), "room-1".into(), Some(2)),
            2_u64,
            Visibility::Public,
            Timestamp::new(30),
            Expiry::Never,
        )),
        Ok(PublishOutcome::Recorded(3))
    );
    assert_eq!(
        host.try_receive(PresenceUpdate::new(
            PresenceAddress::new("carol".into(), "room-1".into(), Some(3)),
            3_u64,
            Visibility::Public,
            Timestamp::new(35),
            Expiry::Never,
        )),
        Err(WireError::LimitExceeded {
            kind: WireLimitKind::SnapshotsPerBaseline,
            actual: 3,
            max: 2,
        }),
        "third entry must be rejected when max_snapshots_per_baseline = 2"
    );

    // Fresh baseline capture MUST succeed cleanly under identical limits.
    let baseline = host
        .baseline(1, &scope, &view_key, &allow_all)
        .expect("all admitted state must remain representable in a fresh baseline");
    assert_eq!(baseline.snapshots.len(), 2);
}

#[test]
fn watch_host_retract_scope_retract_where_and_replica_contains_key() {
    let limits = WireLimits::default();
    let mut host =
        WatchHost::<TestSchema>::new(3, ClockDomain::MonotonicMillis).with_limits(limits);
    let scope = WatchScope::All;
    let view_key = ("viewer", 1_u64);
    let allow_all = by_visibility_label(|_: &Visibility<String>| true);

    let key_a = PresenceEntryKey::new(
        PresenceAddress::new("alice".into(), "room-1".into(), Some(1)),
        10_u64,
    );
    let key_b = PresenceEntryKey::new(
        PresenceAddress::new("bob".into(), "room-1".into(), Some(2)),
        10_u64,
    );
    let key_c = PresenceEntryKey::new(
        PresenceAddress::new("carol".into(), "room-2".into(), Some(3)),
        20_u64,
    );

    for (key, ts) in [(&key_a, 10_u64), (&key_b, 20), (&key_c, 30)] {
        let _ = host
            .try_receive(
                PresenceUpdate::new(
                    key.address.clone(),
                    key.origin,
                    Visibility::Public,
                    Timestamp::new(ts),
                    Expiry::Never,
                )
                .set_activity(Activity::Acting),
            )
            .unwrap();
    }

    let mut replica = RemoteReplica::<TestSchema>::new();
    let sub = replica.begin_request(&scope);
    let base = host.handle_request(&sub, &view_key, &allow_all).unwrap();
    let _ = replica.apply_event(base, &limits).unwrap();
    assert!(replica.contains_key(&key_a));
    assert!(replica.contains_key(&key_b));
    assert!(replica.contains_key(&key_c));

    // Retract everything from origin 10 via `retract_origin`.
    assert_eq!(host.retract_origin(&10), 2);
    let delta = host
        .poll(
            replica.generation(),
            &scope,
            &view_key,
            &allow_all,
            replica.position().unwrap(),
        )
        .unwrap();
    let (outcome, applied) = replica.apply_event_with_changes(delta, &limits).unwrap();
    assert!(matches!(
        outcome,
        ApplyOutcome::DeltaApplied {
            applied_changes: 2,
            ..
        }
    ));
    assert_eq!(applied.len(), 2);
    assert!(applied.iter().all(ruthere::StoreChange::is_removal));
    assert!(!replica.contains_key(&key_a));
    assert!(!replica.contains_key(&key_b));
    assert!(replica.contains_key(&key_c));

    // Retract remaining room-2 via `retract_scope`.
    assert_eq!(host.retract_scope(&WatchScope::Context("room-2".into())), 1);
    let delta2 = host
        .poll(
            replica.generation(),
            &scope,
            &view_key,
            &allow_all,
            replica.position().unwrap(),
        )
        .unwrap();
    let (_, applied2) = replica.apply_event_with_changes(delta2, &limits).unwrap();
    assert_eq!(applied2.len(), 1);
    assert_eq!(applied2[0].entry_key(), key_c);
    assert!(!replica.contains_key(&key_c));
}

#[test]
fn async_watcher_step_with_changes_reports_exact_applied_changes() {
    struct ScriptedTransport {
        sent: Vec<WireWatchRequest<TestSchema>>,
        incoming: VecDeque<WireWatchEvent<TestSchema>>,
    }

    impl WatchTransport<TestSchema> for ScriptedTransport {
        type Error = &'static str;

        async fn send_request(
            &mut self,
            request: WireWatchRequest<TestSchema>,
        ) -> Result<(), Self::Error> {
            self.sent.push(request);
            Ok(())
        }

        async fn next_event(&mut self) -> Result<Option<WireWatchEvent<TestSchema>>, Self::Error> {
            Ok(self.incoming.pop_front())
        }
    }

    let limits = WireLimits::default();
    let mut host =
        WatchHost::<TestSchema>::new(11, ClockDomain::MonotonicMillis).with_limits(limits);
    let scope = WatchScope::Context("room-1".into());
    let view_key = ("alice", 1_u64);
    let allow_all = by_visibility_label(|_: &Visibility<String>| true);

    // Initial entry at seq #1.
    let _ = host
        .try_receive(
            PresenceUpdate::new(
                PresenceAddress::new("alice".into(), "room-1".into(), Some(1)),
                1_u64,
                Visibility::Public,
                Timestamp::new(10),
                Expiry::Never,
            )
            .set_activity(Activity::Observing),
        )
        .unwrap();
    let base = host
        .baseline(1, &scope, &view_key, &allow_all)
        .map(WireWatchEvent::Baseline)
        .unwrap();
    let pos1 = host.position_for(&view_key, &scope);

    // Publish seq #2.
    let _ = host
        .try_receive(
            PresenceUpdate::new(
                PresenceAddress::new("bob".into(), "room-1".into(), Some(2)),
                2_u64,
                Visibility::Public,
                Timestamp::new(20),
                Expiry::Never,
            )
            .set_activity(Activity::Editing),
        )
        .unwrap();
    let delta_1_to_2 = host.poll(1, &scope, &view_key, &allow_all, pos1).unwrap();

    // Publish seq #3, and build an overlapping batch spanning 1..=3.
    let _ = host
        .try_receive(
            PresenceUpdate::new(
                PresenceAddress::new("carol".into(), "room-1".into(), Some(3)),
                3_u64,
                Visibility::Public,
                Timestamp::new(30),
                Expiry::Never,
            )
            .set_activity(Activity::Acting),
        )
        .unwrap();
    let overlapping_1_to_3 = host.poll(1, &scope, &view_key, &allow_all, pos1).unwrap();

    let mut incoming = VecDeque::new();
    incoming.push_back(base);
    incoming.push_back(delta_1_to_2);
    incoming.push_back(overlapping_1_to_3);

    let transport = ScriptedTransport {
        sent: Vec::new(),
        incoming,
    };
    let mut watcher = AsyncWatcher::new(transport, scope, limits);

    // Step 1: Baseline returns empty change list.
    let (outcome1, changes1) = block_on_ready(watcher.step_with_changes()).unwrap();
    assert!(matches!(
        outcome1,
        WatchStepOutcome::BaselineApplied {
            snapshot_count: 1,
            ..
        }
    ));
    assert!(changes1.is_empty());

    // Step 2: Delta 1->2 reports exactly seq #2 ("bob").
    let (outcome2, changes2) = block_on_ready(watcher.step_with_changes()).unwrap();
    assert!(matches!(
        outcome2,
        WatchStepOutcome::DeltaApplied {
            applied_changes: 1,
            ..
        }
    ));
    assert_eq!(changes2.len(), 1);
    assert_eq!(changes2[0].sequence, 2);
    assert_eq!(changes2[0].address().subject, "bob");

    // Step 3: Overlapping batch 1->3 applies and reports ONLY seq #3 ("carol").
    let (outcome3, changes3) = block_on_ready(watcher.step_with_changes()).unwrap();
    assert!(matches!(
        outcome3,
        WatchStepOutcome::DeltaApplied {
            applied_changes: 1,
            ..
        }
    ));
    assert_eq!(changes3.len(), 1);
    assert_eq!(changes3[0].sequence, 3);
    assert_eq!(changes3[0].address().subject, "carol");

    // Step 4: Clean stream close returns empty change list.
    let (outcome4, changes4) = block_on_ready(watcher.step_with_changes()).unwrap();
    assert_eq!(outcome4, WatchStepOutcome::StreamClosed);
    assert!(changes4.is_empty());
}

#[test]
fn recorded_refresh_updates_replica_clocks_without_replaying_facets() {
    let host = WatchHost::<TestSchema>::new(9, ClockDomain::MonotonicMillis);
    assert_eq!(host.refresh_policy(), ruthere::RefreshPolicy::Coalesce);
    let mut host = host.with_refresh_policy(ruthere::RefreshPolicy::Record);
    assert_eq!(host.refresh_policy(), ruthere::RefreshPolicy::Record);
    assert_eq!(
        host.server().refresh_policy(),
        host.server().store().refresh_policy()
    );
    let report = |t| {
        PresenceUpdate::new(
            PresenceAddress::new("a".into(), "b".into(), None),
            1,
            Visibility::Public,
            Timestamp::new(t),
            Expiry::At(Timestamp::new(t + 10)),
        )
        .set_activity(Activity::Acting)
    };
    let scope = WatchScope::All;
    let visible = by_visibility_label(|_: &Visibility<String>| true);
    let mut replica = RemoteReplica::<TestSchema>::new();
    host.try_receive(report(1)).unwrap();
    let request = replica.begin_request(&scope);
    let first = host.handle_request(&request, &(), &visible).unwrap();
    replica.apply_event(first, &host.limits()).unwrap();
    let pos = replica.position().unwrap();
    host.try_receive(report(4).set_last_seen(Timestamp::new(4)))
        .unwrap();
    host.try_receive(report(6)).unwrap();
    let delta = host
        .poll(replica.generation(), &scope, &(), &visible, pos)
        .unwrap();
    let (_, changes) = replica
        .apply_event_with_changes(delta.clone(), &host.limits())
        .unwrap();
    assert_eq!(changes.len(), 2);
    assert_eq!(
        replica.snapshots(),
        host.server().store().snapshots_in_scope(&scope)
    );
    assert_eq!(replica.snapshots()[0].last_seen(), Some(Timestamp::new(4)));
    assert_eq!(
        replica.apply_event(delta, &host.limits()).unwrap(),
        ApplyOutcome::DuplicateIgnored
    );
    assert_eq!(host.expire(Timestamp::new(11)), 0);
    assert_eq!(host.expire(Timestamp::new(16)), 1);
}

#[test]
fn delivery_cursor_bridges_only_scanned_empty_ranges_across_compaction() {
    let mut host =
        WatchHost::<TestSchema>::new(7, ClockDomain::UnixMillis).with_limits(WireLimits {
            max_changes_per_batch: 1,
            ..WireLimits::default()
        });
    let scope = WatchScope::Context("room".to_string());
    let public = by_visibility_label(|v: &Visibility<String>| matches!(v, Visibility::Public));
    let mut replica = RemoteReplica::new();
    let request = replica.begin_request(&scope);
    let event = host.handle_request(&request, &1, &public).unwrap();
    replica.apply_event(event, &host.limits()).unwrap();
    let start = replica.position().unwrap();
    let mut cursor = super::WatchDeliveryCursor::new(replica.generation(), start);

    let update = |room: &str, id: u64, visibility| {
        PresenceUpdate::new(
            PresenceAddress::new("alice".into(), room.to_string(), Some(id)),
            1,
            visibility,
            Timestamp::new(id),
            Expiry::Never,
        )
        .set_activity(Activity::Editing)
    };
    host.receive(update("other", 1, Visibility::Public));
    host.receive(update("room", 2, Visibility::Private));
    assert!(
        host.poll_changed(&mut cursor, &scope, &1, &public)
            .unwrap()
            .is_none()
    );
    assert_eq!(cursor.emitted_position(), start);
    assert_eq!(cursor.scanned_position().sequence, 2);
    host.discard_changes();

    host.receive(update("room", 3, Visibility::Public));
    host.receive(update("room", 4, Visibility::Public));
    for sequence in [3, 4] {
        let event = host
            .poll_changed(&mut cursor, &scope, &1, &public)
            .unwrap()
            .unwrap();
        assert_eq!(cursor.scanned_position().sequence, sequence);
        assert_eq!(cursor.scanned_position(), cursor.emitted_position());
        assert!(matches!(
            replica.apply_event(event, &host.limits()).unwrap(),
            ApplyOutcome::DeltaApplied {
                applied_changes: 1,
                ..
            }
        ));
        assert_eq!(replica.position(), Some(cursor.emitted_position()));
    }
    assert_eq!(replica.len(), 2);
    host.receive(update("other", 5, Visibility::Public));
    assert!(
        host.poll_changed(&mut cursor, &scope, &1, &public)
            .unwrap()
            .is_none()
    );
    let checkpoint = cursor;
    assert!(matches!(
        host.poll_changed(&mut cursor, &scope, &2, &public).unwrap(),
        Some(WireWatchEvent::ResyncRequired {
            reason: ResyncReason::ScopeOrPolicyChanged,
            ..
        })
    ));
    assert_eq!(cursor, checkpoint);
    host.receive(update("room", 6, Visibility::Public));
    host.discard_changes();
    assert!(matches!(
        host.poll_changed(&mut cursor, &scope, &1, &public).unwrap(),
        Some(WireWatchEvent::ResyncRequired {
            reason: ResyncReason::RetainedGap {
                requested_since: 5,
                ..
            },
            ..
        })
    ));
    assert_eq!(cursor, checkpoint);
}

#[test]
fn delivery_cursor_does_not_advance_on_encoding_error_or_restart() {
    let host = WatchHost::<TestSchema>::new(1, ClockDomain::UnixMillis);
    let scope = WatchScope::All;
    let public = by_visibility_label(|_: &Visibility<String>| true);
    let mut cursor = super::WatchDeliveryCursor::new(4, host.position_for(&(), &scope));
    assert_eq!(cursor.generation(), 4);
    assert_eq!(
        host.invalidate_session(cursor.generation(), &scope, &())
            .generation(),
        4
    );
    let initial = cursor;
    let mut host = host.with_limits(WireLimits {
        max_changes_per_update: 0,
        ..WireLimits::default()
    });
    host.receive(
        PresenceUpdate::new(
            PresenceAddress::new("a".into(), "r".into(), None),
            1,
            Visibility::Public,
            Timestamp::new(1),
            Expiry::Never,
        )
        .set_activity(Activity::Acting),
    );
    assert!(matches!(
        host.poll_changed(&mut cursor, &scope, &(), &public),
        Err(WireError::LimitExceeded { .. })
    ));
    assert_eq!(cursor, initial);
    let restarted = WatchHost::<TestSchema>::new(2, ClockDomain::UnixMillis);
    assert!(matches!(
        restarted
            .poll_changed(&mut cursor, &scope, &(), &public)
            .unwrap(),
        Some(WireWatchEvent::ResyncRequired {
            generation: 4,
            reason: ResyncReason::EpochMismatch { .. },
            ..
        })
    ));
    assert_eq!(cursor, initial);
}
