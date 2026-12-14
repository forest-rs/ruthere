// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! End-to-end WebTransport integration tests for `examples/networked_presence`.

use std::sync::Arc;

use ruthere::{Activity, Availability, Timestamp, WatchScope};
use ruthere_wire::v1::{ResyncReason, WireActivity, WireAvailability, WireVisibility};
use ruthere_wire::watch::{AsyncWatcher, WatchStepOutcome};
use ruthere_wire::{ClockDomain, WireLimits};

use example_webtransport::client::{ClientError, PresenceClient};
use example_webtransport::protocol::{
    FacetPatch, MAX_FRAME_BYTES, PublishReceiptOutcome, PublishRequest, RpcErrorCode, RpcResponse,
};
use example_webtransport::schema::{
    Capabilities, NetSchema, PrincipalId, ResourceId, RoomId, RoomVisibility, SessionGrant,
    StatusFacet,
};
use example_webtransport::server::{
    ManualClock, NetworkedPresenceServer, PresenceHub, PresenceServerOptions,
};

fn start_default_server() -> (Arc<ManualClock>, Arc<PresenceHub>, NetworkedPresenceServer) {
    let clock = Arc::new(ManualClock::new(1_000));
    let hub = Arc::new(PresenceHub::new(
        Arc::clone(&clock),
        PresenceServerOptions::default(),
    ));
    let room = RoomId::new("alpha");
    hub.register_token(
        "tok-alice",
        SessionGrant::new(PrincipalId::new("alice"), Capabilities::READ_WRITE)
            .with_team_room(room.clone()),
    );
    hub.register_token(
        "tok-bob",
        SessionGrant::new(PrincipalId::new("bob"), Capabilities::READ_WRITE)
            .with_team_room(room.clone()),
    );
    hub.register_token(
        "tok-auditor",
        SessionGrant::new(PrincipalId::new("auditor"), Capabilities::OBSERVE_ONLY)
            .with_observable_room(room),
    );
    let server = NetworkedPresenceServer::start(Arc::clone(&hub))
        .expect("WebTransport server should bind ephemeral loopback port");
    (clock, hub, server)
}

#[tokio::test]
async fn auth_rejection_and_session_bound_authorization() {
    let (_clock, _hub, server) = start_default_server();

    // Unknown token is rejected at handshake time.
    let err = PresenceClient::connect(&server.url(), server.cert_hash(), "bad-token")
        .await
        .expect_err("unknown token must be rejected");
    assert!(
        matches!(err, ClientError::AuthenticationRejected(_)),
        "expected AuthenticationRejected, got {err:?}"
    );

    let auditor = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-auditor")
        .await
        .expect("auditor connects");
    let alice = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-alice")
        .await
        .expect("alice connects");

    // Observe-only client cannot publish.
    let resp = auditor
        .publish(PublishRequest {
            room: RoomId::new("alpha"),
            resource: ResourceId::new("tab-1"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Observing),
            availability: FacetPatch::Set(WireAvailability::Available),
            focus: FacetPatch::Keep,
        })
        .await
        .expect("RPC completes");
    assert!(
        matches!(
            resp,
            RpcResponse::Error {
                code: RpcErrorCode::Forbidden,
                ..
            }
        ),
        "observe-only publish must be Forbidden, got {resp:?}"
    );

    // Publishing into an unauthorized room is Forbidden.
    let resp = alice
        .publish(PublishRequest {
            room: RoomId::new("secret-room"),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Editing),
            availability: FacetPatch::Set(WireAvailability::Busy),
            focus: FacetPatch::Keep,
        })
        .await
        .expect("RPC completes");
    assert!(
        matches!(
            resp,
            RpcResponse::Error {
                code: RpcErrorCode::Forbidden,
                ..
            }
        ),
        "unauthorized room publish must be Forbidden, got {resp:?}"
    );

    // Mismatched TeamOnly room label is rejected.
    let resp = alice
        .publish(PublishRequest {
            room: RoomId::new("alpha"),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Restricted(RoomVisibility::TeamOnly(RoomId::new("other"))),
            activity: FacetPatch::Set(WireActivity::Editing),
            availability: FacetPatch::Set(WireAvailability::Busy),
            focus: FacetPatch::Keep,
        })
        .await
        .expect("RPC completes");
    assert!(
        matches!(
            resp,
            RpcResponse::Error {
                code: RpcErrorCode::Forbidden,
                ..
            }
        ),
        "mismatched TeamOnly visibility must be Forbidden, got {resp:?}"
    );

    alice.close();
    auditor.close();
    server.shutdown().await;
}

#[tokio::test]
async fn multi_resource_visibility_and_hide_reveal_over_webtransport() {
    let (_clock, _hub, server) = start_default_server();
    let room = RoomId::new("alpha");

    let alice = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-alice")
        .await
        .expect("alice connects");
    let bob = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-bob")
        .await
        .expect("bob connects");
    let auditor = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-auditor")
        .await
        .expect("auditor connects");

    // Alice publishes two resources under the same subject: laptop (Public), terminal (TeamOnly).
    let _ = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Editing),
            availability: FacetPatch::Set(WireAvailability::Busy),
            focus: FacetPatch::Set("pr-review".to_owned()),
        })
        .await
        .expect("publish laptop");
    let _ = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("terminal"),
            visibility: WireVisibility::Restricted(RoomVisibility::TeamOnly(room.clone())),
            activity: FacetPatch::Set(WireActivity::Acting),
            availability: FacetPatch::Set(WireAvailability::Busy),
            focus: FacetPatch::Set("cargo-test".to_owned()),
        })
        .await
        .expect("publish terminal");

    let scope = WatchScope::Context(room.clone());
    let mut bob_watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        bob.open_watch_transport().await.expect("bob watch stream"),
        scope.clone(),
        WireLimits::default(),
    );
    let mut auditor_watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        auditor
            .open_watch_transport()
            .await
            .expect("auditor watch stream"),
        scope,
        WireLimits::default(),
    );

    let bob_step = bob_watcher.step().await.expect("bob baseline");
    let aud_step = auditor_watcher.step().await.expect("auditor baseline");
    assert!(
        matches!(
            bob_step,
            WatchStepOutcome::BaselineApplied {
                snapshot_count: 2,
                ..
            }
        ),
        "bob should see both laptop and terminal, got {bob_step:?}"
    );
    assert!(
        matches!(
            aud_step,
            WatchStepOutcome::BaselineApplied {
                snapshot_count: 1,
                ..
            }
        ),
        "auditor should only see public laptop, got {aud_step:?}"
    );

    // Widen terminal from TeamOnly -> Public with a visibility-only update:
    // auditor must receive Revealed carrying the complete stored facets (including Focus).
    let _ = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("terminal"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Keep,
            availability: FacetPatch::Keep,
            focus: FacetPatch::Keep,
        })
        .await
        .expect("widen terminal visibility");

    let aud_reveal = auditor_watcher.step().await.expect("auditor reveal delta");
    assert!(
        matches!(
            aud_reveal,
            WatchStepOutcome::DeltaApplied {
                applied_changes: 1,
                ..
            }
        ),
        "expected Revealed delta, got {aud_reveal:?}"
    );
    assert_eq!(
        auditor_watcher.replica().len(),
        2,
        "auditor should now see both resources"
    );
    let terminal_snap = auditor_watcher
        .replica()
        .snapshots()
        .into_iter()
        .find(|s| s.address.resource.as_ref() == Some(&ResourceId::new("terminal")))
        .expect("terminal snapshot must be present after reveal");
    assert_eq!(
        terminal_snap.activity(),
        Some(Activity::Acting),
        "revealed snapshot must preserve prior activity"
    );
    assert_eq!(
        terminal_snap.extension_facets().next(),
        Some(&StatusFacet::Focus("cargo-test".to_owned())),
        "revealed snapshot must preserve custom extension facet"
    );

    // Narrow terminal back to TeamOnly -> auditor receives Hidden and drops it.
    let _ = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("terminal"),
            visibility: WireVisibility::Restricted(RoomVisibility::TeamOnly(room.clone())),
            activity: FacetPatch::Keep,
            availability: FacetPatch::Keep,
            focus: FacetPatch::Keep,
        })
        .await
        .expect("narrow terminal visibility");
    let _ = auditor_watcher.step().await.expect("auditor hidden delta");
    assert_eq!(
        auditor_watcher.replica().len(),
        1,
        "auditor must discard hidden terminal entry"
    );

    // Clear custom extension facet on laptop and verify the clear replicates over WebTransport.
    let _ = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Keep,
            availability: FacetPatch::Keep,
            focus: FacetPatch::Clear,
        })
        .await
        .expect("clear focus facet on laptop");
    let _ = auditor_watcher.step().await.expect("auditor clear delta");
    assert_eq!(
        auditor_watcher.replica().snapshots()[0]
            .extension_facets()
            .next(),
        None,
        "cleared custom extension facet must disappear from remote replica"
    );

    // Verify authoritative server roster reflects multi-resource aggregation.
    let roster = bob
        .observe_roster(room)
        .await
        .expect("observe roster succeeds");
    match roster {
        RpcResponse::Roster { entries, .. } => {
            assert_eq!(
                entries.len(),
                1,
                "alice's two resources aggregate into one subject summary"
            );
            assert_eq!(
                entries[0].resources.len(),
                2,
                "bob sees both resources in alice's authoritative summary"
            );
        }
        other => panic!("expected Roster response, got {other:?}"),
    }

    alice.close();
    bob.close();
    auditor.close();
    server.shutdown().await;
}

#[tokio::test]
async fn heartbeat_coalescing_server_authoritative_expiry_and_retract() {
    let (clock, hub, server) = start_default_server();
    let room = RoomId::new("alpha");

    let alice = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-alice")
        .await
        .expect("alice connects");
    let bob = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-bob")
        .await
        .expect("bob connects");

    let _ = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Editing),
            availability: FacetPatch::Set(WireAvailability::Available),
            focus: FacetPatch::Set("coding".to_owned()),
        })
        .await
        .expect("publish laptop");
    let _ = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("terminal"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Acting),
            availability: FacetPatch::Set(WireAvailability::Available),
            focus: FacetPatch::Keep,
        })
        .await
        .expect("publish terminal");

    let mut bob_watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        bob.open_watch_transport().await.expect("bob watch"),
        WatchScope::Context(room.clone()),
        WireLimits::default(),
    );
    let _ = bob_watcher.step().await.expect("initial baseline");
    assert_eq!(
        bob_watcher.replica().len(),
        2,
        "bob initially sees both entries"
    );

    // Heartbeat laptop at t=40_000 -> coalesced (recorded == false, lease extended to 100_000).
    clock.advance_to(40_000);
    let hb = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Keep,
            availability: FacetPatch::Keep,
            focus: FacetPatch::Keep,
        })
        .await
        .expect("heartbeat laptop");
    assert!(
        matches!(
            hb,
            RpcResponse::Published {
                outcome: PublishReceiptOutcome::Refreshed,
                sequence: None,
                expires_at: Some(100_000),
                ..
            }
        ),
        "liveness-only heartbeat must coalesce without advancing sequence, got {hb:?}"
    );

    // Advance past initial expiry (61_000) to 75_000: terminal expires silently,
    // laptop stays alive on Bob's replica despite Bob never receiving a heartbeat delta.
    clock.advance_to(75_000);
    assert_eq!(hub.expire_now(), 1, "only terminal should expire");
    let exp_step = bob_watcher.step().await.expect("expired delta");
    assert!(
        matches!(
            exp_step,
            WatchStepOutcome::DeltaApplied {
                applied_changes: 1,
                ..
            }
        ),
        "bob should receive server-authoritative Expired delta, got {exp_step:?}"
    );
    assert_eq!(
        bob_watcher.replica().len(),
        1,
        "refreshed laptop must remain alive on remote replica"
    );
    assert_eq!(
        bob_watcher.replica().snapshots()[0]
            .address
            .resource
            .as_ref(),
        Some(&ResourceId::new("laptop")),
        "remaining resource must be laptop"
    );

    // Graceful departure of laptop emits Retracted.
    let retract_resp = alice
        .retract(room, ResourceId::new("laptop"))
        .await
        .expect("retract laptop");
    assert!(
        matches!(retract_resp, RpcResponse::Retracted { sequence: Some(_) }),
        "retract should record a sequence, got {retract_resp:?}"
    );
    let retract_step = bob_watcher.step().await.expect("retract delta");
    assert!(
        matches!(
            retract_step,
            WatchStepOutcome::DeltaApplied {
                applied_changes: 1,
                ..
            }
        ),
        "bob should receive Retracted delta, got {retract_step:?}"
    );
    assert!(
        bob_watcher.replica().is_empty(),
        "replica must be empty after retract"
    );

    alice.close();
    bob.close();
    server.shutdown().await;
}

#[tokio::test]
async fn disconnect_reconnect_incremental_resume_and_retained_gap_recovery() {
    let (clock, hub, server) = start_default_server();
    let room = RoomId::new("alpha");

    let alice = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-alice")
        .await
        .expect("alice connects");
    let bob = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-bob")
        .await
        .expect("bob connects");

    let mut bob_watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        bob.open_watch_transport().await.expect("bob watch"),
        WatchScope::Context(room.clone()),
        WireLimits::default(),
    );
    let _ = bob_watcher.step().await.expect("empty baseline");

    // 1. Disconnect, publish while offline, reconnect -> incremental Resume (no baseline).
    bob.close();
    let closed = bob_watcher.step().await.expect("stream closed");
    assert_eq!(
        closed,
        WatchStepOutcome::StreamClosed,
        "disconnect must surface StreamClosed"
    );

    clock.advance_to(2_000);
    let _ = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Editing),
            availability: FacetPatch::Set(WireAvailability::Busy),
            focus: FacetPatch::Set("while-disconnected".to_owned()),
        })
        .await
        .expect("publish while bob offline");

    let bob2 = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-bob")
        .await
        .expect("bob reconnects");
    bob_watcher.replace_transport(bob2.open_watch_transport().await.expect("bob2 watch"));
    let resumed = bob_watcher.step().await.expect("incremental resume");
    assert!(
        matches!(
            resumed,
            WatchStepOutcome::DeltaApplied {
                applied_changes: 1,
                ..
            }
        ),
        "reconnect within retained window must resume incrementally, got {resumed:?}"
    );
    assert_eq!(bob_watcher.replica().len(), 1, "bob caught up missed entry");

    // 2. Disconnect, publish + compact retained log -> RetainedGap -> automatic fresh baseline.
    bob2.close();
    let _ = bob_watcher.step().await.expect("stream closed again");

    clock.advance_to(3_000);
    let _ = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Presenting),
            availability: FacetPatch::Set(WireAvailability::Busy),
            focus: FacetPatch::Set("after-compaction".to_owned()),
        })
        .await
        .expect("publish before compaction");
    let seq = hub.last_sequence();
    assert!(
        hub.compact_changes_through(seq) > 0,
        "compaction removes history"
    );
    assert_eq!(
        hub.retained_floor_sequence(),
        seq,
        "retained floor advanced to latest sequence"
    );

    let bob3 = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-bob")
        .await
        .expect("bob reconnects after compaction");
    bob_watcher.replace_transport(bob3.open_watch_transport().await.expect("bob3 watch"));
    let gap = bob_watcher.step().await.expect("retained gap notice");
    assert!(
        matches!(
            gap,
            WatchStepOutcome::ResyncRequired(ResyncReason::RetainedGap { .. })
        ),
        "expected RetainedGap resync, got {gap:?}"
    );
    let rebuilt = bob_watcher.step().await.expect("rebuilt baseline");
    assert!(
        matches!(
            rebuilt,
            WatchStepOutcome::BaselineApplied {
                snapshot_count: 1,
                ..
            }
        ),
        "expected replacement baseline after RetainedGap, got {rebuilt:?}"
    );
    assert_eq!(
        bob_watcher.replica().snapshots()[0].activity(),
        Some(Activity::Presenting),
        "rebuilt baseline must match latest server state"
    );

    alice.close();
    bob3.close();
    server.shutdown().await;
}

#[tokio::test]
async fn server_restart_epoch_mismatch_triggers_resync() {
    let (_clock1, _hub1, server1) = start_default_server();
    let room = RoomId::new("alpha");

    let alice1 = PresenceClient::connect(&server1.url(), server1.cert_hash(), "tok-alice")
        .await
        .expect("alice connects to server1");
    let _ = alice1
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Editing),
            availability: FacetPatch::Set(WireAvailability::Busy),
            focus: FacetPatch::Keep,
        })
        .await
        .expect("publish on epoch 1");

    let bob1 = PresenceClient::connect(&server1.url(), server1.cert_hash(), "tok-bob")
        .await
        .expect("bob connects to server1");
    let mut bob_watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        bob1.open_watch_transport().await.expect("bob1 watch"),
        WatchScope::Context(room.clone()),
        WireLimits::default(),
    );
    let _ = bob_watcher.step().await.expect("epoch 1 baseline");
    assert_eq!(bob_watcher.replica().len(), 1, "bob synced on epoch 1");

    // Shut down server1 and start server2 with epoch = 2.
    alice1.close();
    bob1.close();
    let _ = bob_watcher.step().await.expect("stream closed");
    server1.shutdown().await;

    let clock2 = Arc::new(ManualClock::new(5_000));
    let hub2 = Arc::new(PresenceHub::new(
        clock2,
        PresenceServerOptions {
            epoch: 2,
            ..PresenceServerOptions::default()
        },
    ));
    hub2.register_token(
        "tok-bob",
        SessionGrant::new(PrincipalId::new("bob"), Capabilities::READ_WRITE)
            .with_team_room(room.clone()),
    );
    let server2 = NetworkedPresenceServer::start(hub2).expect("server2 starts");
    let bob2 = PresenceClient::connect(&server2.url(), server2.cert_hash(), "tok-bob")
        .await
        .expect("bob connects to restarted server2");
    assert_eq!(bob2.server_epoch(), 2, "server2 advertises epoch 2");

    bob_watcher.replace_transport(bob2.open_watch_transport().await.expect("bob2 watch"));
    let epoch_notice = bob_watcher.step().await.expect("epoch mismatch notice");
    assert_eq!(
        epoch_notice,
        WatchStepOutcome::ResyncRequired(ResyncReason::EpochMismatch {
            requested_epoch: 1,
            current_epoch: 2,
        }),
        "reconnecting after server restart must surface EpochMismatch"
    );
    let fresh = bob_watcher.step().await.expect("epoch 2 baseline");
    assert!(
        matches!(
            fresh,
            WatchStepOutcome::BaselineApplied {
                snapshot_count: 0,
                ..
            }
        ),
        "restarted empty server must deliver clean empty baseline, got {fresh:?}"
    );
    assert!(
        bob_watcher.replica().is_empty(),
        "stale pre-restart entries must be cleared"
    );

    bob2.close();
    server2.shutdown().await;
}

#[tokio::test]
async fn dynamic_permission_revocation_and_disconnected_policy_change() {
    let (_clock, hub, server) = start_default_server();
    let room = RoomId::new("alpha");
    let bob_id = PrincipalId::new("bob");

    let alice = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-alice")
        .await
        .expect("alice connects");
    let _ = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Editing),
            availability: FacetPatch::Set(WireAvailability::Available),
            focus: FacetPatch::Keep,
        })
        .await
        .expect("publish laptop");
    let _ = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("terminal"),
            visibility: WireVisibility::Restricted(RoomVisibility::TeamOnly(room.clone())),
            activity: FacetPatch::Set(WireActivity::Acting),
            availability: FacetPatch::Set(WireAvailability::Busy),
            focus: FacetPatch::Keep,
        })
        .await
        .expect("publish terminal");

    // 1. Live revocation while Bob is connected -> immediate ScopeOrPolicyChanged.
    let bob = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-bob")
        .await
        .expect("bob connects");
    let mut bob_watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        bob.open_watch_transport().await.expect("bob watch"),
        WatchScope::Context(room.clone()),
        WireLimits::default(),
    );
    let _ = bob_watcher.step().await.expect("initial baseline");
    assert_eq!(bob_watcher.replica().len(), 2, "bob sees both entries");

    assert!(
        hub.update_grant(&bob_id, |grant| {
            grant.team_rooms.remove(&room);
        }),
        "grant update succeeds"
    );
    let invalidation = bob_watcher.step().await.expect("live policy invalidation");
    assert_eq!(
        invalidation,
        WatchStepOutcome::ResyncRequired(ResyncReason::ScopeOrPolicyChanged),
        "live revocation must emit ScopeOrPolicyChanged"
    );
    let narrowed = bob_watcher.step().await.expect("narrowed baseline");
    assert!(
        matches!(
            narrowed,
            WatchStepOutcome::BaselineApplied {
                snapshot_count: 1,
                ..
            }
        ),
        "bob must rebuild narrowed baseline with 1 entry, got {narrowed:?}"
    );

    // 2. Policy widens while Bob is disconnected (with ZERO intervening store writes!).
    bob.close();
    let _ = bob_watcher.step().await.expect("stream closed");
    assert!(
        hub.update_grant(&bob_id, |grant| {
            grant.team_rooms.insert(room.clone());
        }),
        "disconnected grant widening succeeds"
    );

    let bob2 = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-bob")
        .await
        .expect("bob reconnects");
    bob_watcher.replace_transport(bob2.open_watch_transport().await.expect("bob2 watch"));
    let resume_resync = bob_watcher
        .step()
        .await
        .expect("disconnected policy change resync");
    assert_eq!(
        resume_resync,
        WatchStepOutcome::ResyncRequired(ResyncReason::ScopeOrPolicyChanged),
        "stale ViewToken must force ScopeOrPolicyChanged even with zero store writes"
    );
    let widened = bob_watcher.step().await.expect("widened baseline");
    assert!(
        matches!(
            widened,
            WatchStepOutcome::BaselineApplied {
                snapshot_count: 2,
                ..
            }
        ),
        "bob must rebuild widened baseline with 2 entries, got {widened:?}"
    );

    // 3. Revoking observe capability completely invalidates the live watcher and
    // closes the stream on re-subscribe instead of hanging.
    assert!(
        hub.update_grant(&bob_id, |grant| {
            grant.capabilities.observe = false;
        }),
        "observe capability revocation succeeds"
    );
    let revoke_notice = bob_watcher.step().await.expect("observe revocation resync");
    assert_eq!(
        revoke_notice,
        WatchStepOutcome::ResyncRequired(ResyncReason::ScopeOrPolicyChanged),
        "revoking observe capability must emit ScopeOrPolicyChanged"
    );
    let closed_after_revoke = bob_watcher
        .step()
        .await
        .expect("stream closes when observe capability is revoked");
    assert_eq!(
        closed_after_revoke,
        WatchStepOutcome::StreamClosed,
        "re-subscribing without observe capability must close the watch stream cleanly"
    );
    assert!(
        bob_watcher.replica().is_empty(),
        "revoked watcher must retain no entries"
    );

    alice.close();
    bob2.close();
    server.shutdown().await;
}

#[tokio::test]
async fn slow_consumer_overflow_and_bounded_frame_rejection() {
    let room = RoomId::new("alpha");
    let clock = Arc::new(ManualClock::new(100));
    let tight_limits = WireLimits {
        max_changes_per_batch: 1,
        ..WireLimits::default()
    };
    let hub = Arc::new(PresenceHub::new(
        Arc::clone(&clock),
        PresenceServerOptions {
            epoch: 7,
            lease_duration: 60_000,
            clock_domain: ClockDomain::MonotonicMillis,
            wire_limits: tight_limits,
            watch_queue_capacity: 1,
            max_frame_bytes: MAX_FRAME_BYTES,
            ..PresenceServerOptions::default()
        },
    ));
    hub.register_token(
        "tok-alice",
        SessionGrant::new(PrincipalId::new("alice"), Capabilities::READ_WRITE)
            .with_team_room(room.clone()),
    );
    let server = NetworkedPresenceServer::start(Arc::clone(&hub)).expect("server starts");

    let client = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-alice")
        .await
        .expect("alice connects");

    // 1. Oversized frame header is rejected before allocation without disrupting the connection.
    let oversized_len = u32::try_from(MAX_FRAME_BYTES + 1024).expect("fits u32");
    let rejected = client
        .send_oversized_frame(oversized_len)
        .await
        .expect("oversized stream probe runs");
    assert!(
        rejected,
        "server must reject oversized frame without returning a response"
    );

    // 2. Slow-consumer overflow (queue capacity = 1, batch size = 1, 2 missed changes) -> SlowConsumer.
    let mut watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        client.open_watch_transport().await.expect("watch stream"),
        WatchScope::Context(room.clone()),
        tight_limits,
    );
    let _ = watcher.step().await.expect("initial empty baseline");

    client.close();
    let _ = watcher.step().await.expect("stream closed");

    let client2 = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-alice")
        .await
        .expect("alice reconnects");
    for idx in 1..=2 {
        clock.advance_by(10);
        let _ = client2
            .publish(PublishRequest {
                room: room.clone(),
                resource: ResourceId::new(format!("r-{idx}")),
                visibility: WireVisibility::Public,
                activity: FacetPatch::Set(WireActivity::from(Activity::Acting)),
                availability: FacetPatch::Set(WireAvailability::from(Availability::Available)),
                focus: FacetPatch::Set(format!("task-{idx}")),
            })
            .await
            .expect("publish succeeds");
    }

    watcher.replace_transport(
        client2
            .open_watch_transport()
            .await
            .expect("watch stream 2"),
    );
    let overflow = watcher.step().await.expect("slow consumer notice");
    assert_eq!(
        overflow,
        WatchStepOutcome::ResyncRequired(ResyncReason::SlowConsumer),
        "exceeding watch_queue_capacity must emit SlowConsumer"
    );
    assert!(
        hub.total_dropped_watch_events() > 0,
        "dropped watch event counter should record overflow"
    );

    let recovered = watcher.step().await.expect("recovery baseline");
    assert!(
        matches!(
            recovered,
            WatchStepOutcome::BaselineApplied {
                snapshot_count: 2,
                ..
            }
        ),
        "fresh-generation baseline must restore all 2 live entries, got {recovered:?}"
    );
    assert_eq!(
        hub.live_entry_count(),
        watcher.replica().len(),
        "replica must converge exactly to authoritative server state"
    );

    client2.close();
    server.shutdown().await;
}

#[tokio::test]
async fn bounded_admission_rejects_snapshot_facet_limit_violation() {
    let room = RoomId::new("alpha");
    let clock = Arc::new(ManualClock::new(100));
    let tight_limits = WireLimits {
        max_facets_per_snapshot: 1,
        ..WireLimits::default()
    };
    let hub = Arc::new(PresenceHub::new(
        Arc::clone(&clock),
        PresenceServerOptions {
            epoch: 20,
            wire_limits: tight_limits,
            ..PresenceServerOptions::default()
        },
    ));
    hub.register_token(
        "tok-alice",
        SessionGrant::new(PrincipalId::new("alice"), Capabilities::READ_WRITE)
            .with_team_room(room.clone()),
    );
    let server = NetworkedPresenceServer::start(Arc::clone(&hub)).expect("server starts");
    let alice = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-alice")
        .await
        .expect("alice connects");

    // First single-facet update fits within max_facets_per_snapshot = 1.
    let first = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Editing),
            availability: FacetPatch::Keep,
            focus: FacetPatch::Keep,
        })
        .await
        .expect("first publish RPC completes");
    assert!(
        matches!(
            first,
            RpcResponse::Published {
                outcome: PublishReceiptOutcome::Recorded,
                ..
            }
        ),
        "first single-facet publish must succeed, got {first:?}"
    );

    // Second distinct facet on the same entry would materialize 2 facets (> 1)
    // and must be rejected before mutating the store.
    clock.advance_by(10);
    let second = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Keep,
            availability: FacetPatch::Set(WireAvailability::Busy),
            focus: FacetPatch::Keep,
        })
        .await
        .expect("second publish RPC completes");
    assert!(
        matches!(
            second,
            RpcResponse::Error {
                code: RpcErrorCode::LimitExceeded,
                ..
            }
        ),
        "materialized facet overflow must return LimitExceeded, got {second:?}"
    );

    // Fresh watcher baseline must still succeed cleanly under identical limits.
    let mut watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        alice.open_watch_transport().await.expect("watch stream"),
        WatchScope::Context(room),
        tight_limits,
    );
    let baseline = watcher.step().await.expect("fresh baseline must succeed");
    assert!(
        matches!(
            baseline,
            WatchStepOutcome::BaselineApplied {
                snapshot_count: 1,
                ..
            }
        ),
        "expected valid 1-snapshot baseline, got {baseline:?}"
    );
    assert_eq!(
        watcher.replica().snapshots()[0].facets.len(),
        1,
        "rejected second facet must not have mutated stored state"
    );

    alice.close();
    server.shutdown().await;
}

#[tokio::test]
async fn bounded_admission_rejects_oversized_baseline_and_roster_frames() {
    let room = RoomId::new("alpha");
    let clock = Arc::new(ManualClock::new(100));
    let max_frame_bytes = 4 * 1024;
    let hub = Arc::new(PresenceHub::new(
        Arc::clone(&clock),
        PresenceServerOptions {
            epoch: 21,
            max_frame_bytes,
            ..PresenceServerOptions::default()
        },
    ));
    hub.register_token(
        "tok-alice",
        SessionGrant::new(PrincipalId::new("alice"), Capabilities::READ_WRITE)
            .with_team_room(room.clone()),
    );
    let server = NetworkedPresenceServer::start(Arc::clone(&hub)).expect("server starts");
    let alice = PresenceClient::connect_with_limit(
        &server.url(),
        server.cert_hash(),
        "tok-alice",
        max_frame_bytes,
    )
    .await
    .expect("alice connects");

    let long_focus = "x".repeat(200);
    let mut accepted = 0_usize;
    let mut rejected = false;
    for idx in 0..40 {
        clock.advance_by(1);
        let resp = alice
            .publish(PublishRequest {
                room: room.clone(),
                resource: ResourceId::new(format!("res-{idx}")),
                visibility: WireVisibility::Public,
                activity: FacetPatch::Set(WireActivity::Editing),
                availability: FacetPatch::Set(WireAvailability::Available),
                focus: FacetPatch::Set(long_focus.clone()),
            })
            .await
            .expect("publish RPC completes");
        match resp {
            RpcResponse::Published {
                outcome: PublishReceiptOutcome::Recorded,
                ..
            } => {
                accepted += 1;
            }
            RpcResponse::Error {
                code: RpcErrorCode::LimitExceeded,
                ..
            } => {
                rejected = true;
                break;
            }
            other => panic!("unexpected publish response: {other:?}"),
        }
    }
    assert!(
        accepted > 0,
        "at least one entry should fit within frame budget"
    );
    assert!(
        rejected,
        "admission must reject entries once baseline/roster would exceed max_frame_bytes"
    );

    // Fresh watcher baseline must succeed over WebTransport (never StreamClosed).
    let mut watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        alice.open_watch_transport().await.expect("watch stream"),
        WatchScope::Context(room.clone()),
        WireLimits::default(),
    );
    let baseline = watcher.step().await.expect("fresh baseline succeeds");
    assert!(
        matches!(
            baseline,
            WatchStepOutcome::BaselineApplied { snapshot_count, .. } if snapshot_count == accepted
        ),
        "fresh baseline must deliver all {accepted} accepted entries, got {baseline:?}"
    );

    // Authoritative roster query must also succeed (never EmptyResponse).
    let roster = alice
        .observe_roster(room)
        .await
        .expect("roster query succeeds");
    match roster {
        RpcResponse::Roster { entries, .. } => {
            assert_eq!(entries.len(), 1, "one subject in room");
            assert_eq!(
                entries[0].resources.len(),
                accepted,
                "roster must contain all {accepted} accepted resources"
            );
        }
        other => panic!("expected Roster response, got {other:?}"),
    }

    alice.close();
    server.shutdown().await;
}

#[tokio::test]
async fn in_lock_clock_and_explicit_ignored_stale_receipt() {
    let room = RoomId::new("alpha");
    let alice_id = PrincipalId::new("alice");
    let clock = Arc::new(ManualClock::new(500));
    let hub = Arc::new(PresenceHub::new(
        Arc::clone(&clock),
        PresenceServerOptions::default(),
    ));
    hub.register_token(
        "tok-alice",
        SessionGrant::new(alice_id.clone(), Capabilities::READ_WRITE).with_team_room(room.clone()),
    );

    let first = hub.handle_publish(
        &alice_id,
        PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Editing),
            availability: FacetPatch::Set(WireAvailability::Available),
            focus: FacetPatch::Keep,
        },
    );
    assert!(
        matches!(
            first,
            RpcResponse::Published {
                observed_at: 500,
                expires_at: Some(60_500),
                outcome: PublishReceiptOutcome::Recorded,
                sequence: Some(1),
            }
        ),
        "first publish should record at t=500, got {first:?}"
    );

    // An explicitly stale observation must report IgnoredStale with no applied lease expiry.
    let stale = hub.handle_publish_at(
        &alice_id,
        PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Keep,
            availability: FacetPatch::Keep,
            focus: FacetPatch::Keep,
        },
        Timestamp::new(400),
    );
    assert_eq!(
        stale,
        RpcResponse::Published {
            observed_at: 400,
            expires_at: None,
            outcome: PublishReceiptOutcome::IgnoredStale,
            sequence: None,
        },
        "stale observation must explicitly report IgnoredStale without claiming a lease refresh"
    );

    // Concurrent RPC publishes while the clock advances must never observe out-of-order stale receipts.
    let server = NetworkedPresenceServer::start(Arc::clone(&hub)).expect("server starts");
    let client = Arc::new(
        PresenceClient::connect(&server.url(), server.cert_hash(), "tok-alice")
            .await
            .expect("alice connects"),
    );

    let mut tasks = Vec::new();
    for step in 1_u64..=16 {
        let c = Arc::clone(&client);
        let clk = Arc::clone(&clock);
        let r = room.clone();
        tasks.push(tokio::spawn(async move {
            clk.advance_by(step);
            c.publish(PublishRequest {
                room: r,
                resource: ResourceId::new("laptop"),
                visibility: WireVisibility::Public,
                activity: FacetPatch::Keep,
                availability: FacetPatch::Keep,
                focus: FacetPatch::Keep,
            })
            .await
            .expect("concurrent publish RPC succeeds")
        }));
    }

    for task in tasks {
        let resp = task.await.expect("task completes");
        assert!(
            matches!(
                resp,
                RpcResponse::Published {
                    outcome: PublishReceiptOutcome::Refreshed,
                    expires_at: Some(_),
                    ..
                }
            ),
            "in-lock clock sampling must prevent concurrent out-of-order IgnoredStale, got {resp:?}"
        );
    }

    client.close();
    server.shutdown().await;
}

#[tokio::test]
async fn writer_termination_releases_subscriber_promptly() {
    let (clock, hub, server) = start_default_server();
    let room = RoomId::new("alpha");

    let alice = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-alice")
        .await
        .expect("alice connects");
    let bob = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-bob")
        .await
        .expect("bob connects");

    let mut bob_watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        bob.open_watch_transport().await.expect("bob watch"),
        WatchScope::Context(room.clone()),
        WireLimits::default(),
    );
    let _ = bob_watcher.step().await.expect("initial baseline");
    assert_eq!(hub.subscriber_count(), 1, "subscriber registered");

    // Stop only the client's receive half (QUIC STOP_SENDING) while keeping
    // bob's connection and watcher (and its send half) alive, then trigger a
    // server-side write failure.
    bob_watcher.transport_mut().stop_receiving();

    for idx in 1..=3 {
        clock.advance_by(10);
        let _ = alice
            .publish(PublishRequest {
                room: room.clone(),
                resource: ResourceId::new(format!("trigger-{idx}")),
                visibility: WireVisibility::Public,
                activity: FacetPatch::Set(WireActivity::Acting),
                availability: FacetPatch::Set(WireAvailability::Available),
                focus: FacetPatch::Keep,
            })
            .await
            .expect("publish succeeds");
        if hub.subscriber_count() == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // Even before bob drops its watcher or closes its connection, server
    // writer termination must have aborted the reader and unregistered the subscriber.
    let mut cleaned = false;
    for _ in 0..50 {
        if hub.subscriber_count() == 0 {
            cleaned = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        cleaned,
        "server must unregister subscriber promptly upon writer failure even while client still holds watcher"
    );

    drop(bob_watcher);
    alice.close();
    bob.close();
    server.shutdown().await;
}

#[tokio::test]
async fn bounded_admission_rejects_summary_snapshot_limit_and_preserves_valid_roster() {
    let room = RoomId::new("alpha");
    let clock = Arc::new(ManualClock::new(100));
    let tight_limits = WireLimits {
        max_snapshots_per_summary: 1,
        ..WireLimits::default()
    };
    let hub = Arc::new(PresenceHub::new(
        Arc::clone(&clock),
        PresenceServerOptions {
            epoch: 30,
            wire_limits: tight_limits,
            ..PresenceServerOptions::default()
        },
    ));
    hub.register_token(
        "tok-alice",
        SessionGrant::new(PrincipalId::new("alice"), Capabilities::READ_WRITE)
            .with_team_room(room.clone()),
    );
    hub.register_token(
        "tok-bob",
        SessionGrant::new(PrincipalId::new("bob"), Capabilities::READ_WRITE)
            .with_team_room(room.clone()),
    );
    let server = NetworkedPresenceServer::start(Arc::clone(&hub)).expect("server starts");

    let alice = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-alice")
        .await
        .expect("alice connects");
    let bob = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-bob")
        .await
        .expect("bob connects");

    // First resource for alice fits within max_snapshots_per_summary = 1.
    let first = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Editing),
            availability: FacetPatch::Set(WireAvailability::Available),
            focus: FacetPatch::Keep,
        })
        .await
        .expect("first publish completes");
    assert!(
        matches!(
            first,
            RpcResponse::Published {
                outcome: PublishReceiptOutcome::Recorded,
                ..
            }
        ),
        "first resource must be accepted, got {first:?}"
    );

    // Second resource for alice in the same room must be rejected with LimitExceeded.
    clock.advance_by(10);
    let second = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("terminal"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Acting),
            availability: FacetPatch::Set(WireAvailability::Busy),
            focus: FacetPatch::Keep,
        })
        .await
        .expect("second publish completes");
    assert!(
        matches!(
            second,
            RpcResponse::Error {
                code: RpcErrorCode::LimitExceeded,
                ..
            }
        ),
        "exceeding max_snapshots_per_summary must return LimitExceeded, got {second:?}"
    );

    // Another subject (bob) in the same room can still publish 1 resource.
    let bob_first = bob
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("workstation"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Observing),
            availability: FacetPatch::Set(WireAvailability::Available),
            focus: FacetPatch::Keep,
        })
        .await
        .expect("bob publish completes");
    assert!(
        matches!(
            bob_first,
            RpcResponse::Published {
                outcome: PublishReceiptOutcome::Recorded,
                ..
            }
        ),
        "per-subject summary limit must not block another subject, got {bob_first:?}"
    );

    // Every returned WireSubjectSummary must convert canonically under identical WireLimits.
    let roster = bob
        .observe_roster(room)
        .await
        .expect("observe roster succeeds");
    match roster {
        RpcResponse::Roster { entries, .. } => {
            assert_eq!(entries.len(), 2, "both alice and bob summaries present");
            for wire_summary in entries {
                let canonical = wire_summary
                    .try_into_canonical(&tight_limits)
                    .expect("admitted roster summary must validate under identical WireLimits");
                assert_eq!(
                    canonical.resources.len(),
                    1,
                    "each summary must stay within max_snapshots_per_summary = 1"
                );
            }
        }
        other => panic!("expected Roster response, got {other:?}"),
    }

    alice.close();
    bob.close();
    server.shutdown().await;
}

#[tokio::test]
async fn roster_admission_survives_dominance_tie_breaks_expiry_and_visibility_filtering() {
    let room = RoomId::new("alpha");
    let clock = Arc::new(ManualClock::new(100));
    let max_frame_bytes = 4 * 1024;
    let hub = Arc::new(PresenceHub::new(
        Arc::clone(&clock),
        PresenceServerOptions {
            epoch: 31,
            lease_duration: 50,
            max_frame_bytes,
            ..PresenceServerOptions::default()
        },
    ));
    hub.register_token(
        "tok-alice",
        SessionGrant::new(PrincipalId::new("alice"), Capabilities::READ_WRITE)
            .with_team_room(room.clone()),
    );
    hub.register_token(
        "tok-bob",
        SessionGrant::new(PrincipalId::new("bob"), Capabilities::READ_WRITE)
            .with_team_room(room.clone()),
    );
    hub.register_token(
        "tok-auditor",
        SessionGrant::new(PrincipalId::new("auditor"), Capabilities::OBSERVE_ONLY)
            .with_observable_room(room.clone()),
    );
    let server = NetworkedPresenceServer::start(Arc::clone(&hub)).expect("server starts");

    let alice = PresenceClient::connect_with_limit(
        &server.url(),
        server.cert_hash(),
        "tok-alice",
        max_frame_bytes,
    )
    .await
    .expect("alice connects");
    let bob = PresenceClient::connect_with_limit(
        &server.url(),
        server.cert_hash(),
        "tok-bob",
        max_frame_bytes,
    )
    .await
    .expect("bob connects");
    let auditor = PresenceClient::connect_with_limit(
        &server.url(),
        server.cert_hash(),
        "tok-auditor",
        max_frame_bytes,
    )
    .await
    .expect("auditor connects");

    // 1. Short dominant resource (TeamOnly, Editing) published first at t=100
    //    so it both wins dominance AND expires first (at t=150).
    let short_resp = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("s"),
            visibility: WireVisibility::Restricted(RoomVisibility::TeamOnly(room.clone())),
            activity: FacetPatch::Set(WireActivity::Editing),
            availability: FacetPatch::Set(WireAvailability::Busy),
            focus: FacetPatch::Keep,
        })
        .await
        .expect("short dominant publish completes");
    assert!(
        matches!(
            short_resp,
            RpcResponse::Published {
                outcome: PublishReceiptOutcome::Recorded,
                ..
            }
        ),
        "short dominant publish must succeed, got {short_resp:?}"
    );

    // 2. Long-ID resource (Public, Presenting) published at t=120 (expires later at t=170).
    clock.advance_to(120);
    let long_id = format!("long-res-{}", "a".repeat(600));
    let long_resp = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new(long_id.clone()),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Presenting),
            availability: FacetPatch::Set(WireAvailability::Available),
            focus: FacetPatch::Keep,
        })
        .await
        .expect("long-id publish completes");
    assert!(
        matches!(
            long_resp,
            RpcResponse::Published {
                outcome: PublishReceiptOutcome::Recorded,
                ..
            }
        ),
        "long-id publish must succeed, got {long_resp:?}"
    );

    // 3. Fill the room right up to the 4 KiB frame limit with additional entries.
    let mut rejected = false;
    for idx in 0..30 {
        let resp = alice
            .publish(PublishRequest {
                room: room.clone(),
                resource: ResourceId::new(format!("fill-{idx:02}")),
                visibility: WireVisibility::Public,
                activity: FacetPatch::Set(WireActivity::Observing),
                availability: FacetPatch::Set(WireAvailability::Available),
                focus: FacetPatch::Set("f".repeat(120)),
            })
            .await
            .expect("filler publish completes");
        if matches!(
            resp,
            RpcResponse::Error {
                code: RpcErrorCode::LimitExceeded,
                ..
            }
        ) {
            rejected = true;
            break;
        }
    }
    assert!(rejected, "room should saturate its 4 KiB frame budget");

    // 4. Live roster for Bob (short resource dominant) must fit and validate.
    let bob_roster_before = bob
        .observe_roster(room.clone())
        .await
        .expect("bob roster before expiry succeeds");
    match bob_roster_before {
        RpcResponse::Roster { entries, .. } => {
            assert_eq!(
                entries[0].dominant_resource,
                Some(ResourceId::new("s")),
                "short Presenting resource should dominate initially"
            );
            entries[0]
                .clone()
                .try_into_canonical(&WireLimits::default())
                .expect("bob roster validates canonically");
        }
        other => panic!("expected valid Roster for bob, got {other:?}"),
    }

    // 5. Visibility-filtered roster for Auditor hides the short TeamOnly resource,
    //    promoting the 609-byte long-ID resource to dominant; must still fit <= 4 KiB!
    let aud_roster = auditor
        .observe_roster(room.clone())
        .await
        .expect("auditor visibility-filtered roster succeeds");
    match aud_roster {
        RpcResponse::Roster { entries, .. } => {
            assert_eq!(
                entries[0].dominant_resource,
                Some(ResourceId::new(long_id.clone())),
                "auditor must see long-ID resource as dominant when TeamOnly short resource is hidden"
            );
            entries[0]
                .clone()
                .try_into_canonical(&WireLimits::default())
                .expect("auditor roster validates canonically");
        }
        other => panic!("expected valid Roster for auditor, got {other:?}"),
    }

    // 6. Expire the short dominant resource at t=155, promoting the long-ID resource
    //    to dominant on the live server; Bob's roster must STILL fit <= 4 KiB!
    clock.advance_to(155);
    assert_eq!(
        hub.expire_now(),
        1,
        "short dominant resource expires at t=155"
    );
    let bob_roster_after = bob
        .observe_roster(room.clone())
        .await
        .expect("bob roster after short dominant expiry succeeds");
    match bob_roster_after {
        RpcResponse::Roster { entries, .. } => {
            assert_eq!(
                entries[0].dominant_resource,
                Some(ResourceId::new(long_id.clone())),
                "long-ID resource must now dominate after short resource expired"
            );
            entries[0]
                .clone()
                .try_into_canonical(&WireLimits::default())
                .expect("post-expiry roster validates canonically");
        }
        other => panic!("expected valid post-expiry Roster for bob, got {other:?}"),
    }

    // 7. Pure liveness heartbeat at t=160 still succeeds in O(1) even near the
    //    4 KiB frame ceiling and keeps the roster within budget.
    clock.advance_to(160);
    let hb = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new(long_id.clone()),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Keep,
            availability: FacetPatch::Keep,
            focus: FacetPatch::Keep,
        })
        .await
        .expect("heartbeat succeeds");
    assert!(
        matches!(
            hb,
            RpcResponse::Published {
                outcome: PublishReceiptOutcome::Refreshed,
                ..
            }
        ),
        "liveness heartbeat must succeed as Refreshed even at frame ceiling, got {hb:?}"
    );
    let final_roster = bob
        .observe_roster(room.clone())
        .await
        .expect("roster after heartbeat succeeds");
    assert!(
        matches!(final_roster, RpcResponse::Roster { .. }),
        "roster must remain representable after heartbeat, got {final_roster:?}"
    );

    // 8. Advancing to a 20-digit timestamp and heartbeating a live entry still
    //    fits cleanly within the u64::MAX-budgeted frame ceiling.
    clock.advance_to(10_000_000_000_000_000_000);
    let _ = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new(long_id.clone()),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Presenting),
            availability: FacetPatch::Set(WireAvailability::Available),
            focus: FacetPatch::Keep,
        })
        .await
        .expect("20-digit publish succeeds");
    clock.advance_to(10_000_000_000_000_000_010);
    let hb_20 = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new(long_id),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Keep,
            availability: FacetPatch::Keep,
            focus: FacetPatch::Keep,
        })
        .await
        .expect("20-digit heartbeat succeeds");
    assert!(
        matches!(
            hb_20,
            RpcResponse::Published {
                outcome: PublishReceiptOutcome::Refreshed,
                ..
            }
        ),
        "20-digit liveness heartbeat must succeed as Refreshed, got {hb_20:?}"
    );
    let roster_20 = bob
        .observe_roster(room)
        .await
        .expect("20-digit roster succeeds");
    assert!(
        matches!(roster_20, RpcResponse::Roster { .. }),
        "20-digit roster must remain representable, got {roster_20:?}"
    );

    alice.close();
    bob.close();
    auditor.close();
    server.shutdown().await;
}
