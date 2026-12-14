// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Runnable WebTransport presence proving ground for `ruthere` + `ruthere_wire`.
//!
//! Demonstrates:
//! - A local WebTransport presence server (`wtransport 0.7`, SHA-256 pinning)
//! - Multiple independently connected clients with session-bound publication
//! - Multiple resources belonging to one subject
//! - Application-owned authentication, authorization, and visibility policies
//! - Incremental watching (`AsyncWatcher` + `RemoteReplica`) and projected rosters
//! - Heartbeat coalescing, graceful departure, and silent lease expiry
//! - Disconnect, incremental `Resume`, and forced `RetainedGap` recovery
//! - Dynamic permission changes (`ScopeOrPolicyChanged`) and slow-consumer recovery

mod ui;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use example_webtransport::client::PresenceClient;
use example_webtransport::protocol::{
    FacetPatch, MAX_FRAME_BYTES, PublishReceiptOutcome, PublishRequest, RpcResponse,
};
use example_webtransport::schema::{
    Capabilities, NetSchema, PrincipalId, ResourceId, RoomId, RoomVisibility, SessionGrant,
};
use example_webtransport::server::{
    ManualClock, NetworkedPresenceServer, PresenceHub, PresenceServerOptions,
};
use ruthere::{Activity, Availability, WatchScope};
use ruthere_wire::v1::{ResyncReason, WireActivity, WireAvailability, WireVisibility};
use ruthere_wire::watch::{AsyncWatcher, WatchStepOutcome};
use ruthere_wire::{ClockDomain, WireLimits};

use crate::ui::{COLOR_BLUE, COLOR_CYAN, COLOR_GREEN, COLOR_MAGENTA, COLOR_RED, COLOR_YELLOW, Ui};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let ui = Ui::detect();
    let room = RoomId::new("eng-room");
    let alice_id = PrincipalId::new("alice");
    let bob_id = PrincipalId::new("bob");
    let auditor_id = PrincipalId::new("auditor");

    // 1. Start local WebTransport presence server with deterministic server clock.
    let clock = Arc::new(ManualClock::new(1_000));
    let hub = Arc::new(PresenceHub::new(
        Arc::clone(&clock),
        PresenceServerOptions {
            epoch: 1,
            lease_duration: 60_000,
            clock_domain: ClockDomain::MonotonicMillis,
            wire_limits: WireLimits::default(),
            watch_queue_capacity: 16,
            max_frame_bytes: MAX_FRAME_BYTES,
            ..PresenceServerOptions::default()
        },
    ));

    hub.register_token(
        "tok-alice",
        SessionGrant::new(alice_id.clone(), Capabilities::READ_WRITE).with_team_room(room.clone()),
    );
    hub.register_token(
        "tok-bob",
        SessionGrant::new(bob_id.clone(), Capabilities::READ_WRITE).with_team_room(room.clone()),
    );
    hub.register_token(
        "tok-auditor",
        SessionGrant::new(auditor_id.clone(), Capabilities::OBSERVE_ONLY)
            .with_observable_room(room.clone()),
    );

    let server = NetworkedPresenceServer::start(Arc::clone(&hub))?;

    ui.banner("🌐", "Networked Presence Flow (WebTransport)");
    ui.kv("endpoint", &server.url());
    ui.kv("room", &room.to_string());
    ui.kv("server epoch", "1  (lease = 60,000 ms, monotonic ms)");
    ui.kv(
        "transport security",
        "self-signed TLS + SHA-256 cert pinning",
    );

    // 2. Connect three independent WebTransport clients (certificate-pinned).
    let alice = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-alice").await?;
    let bob = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-bob").await?;
    let auditor = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-auditor").await?;

    ui.section("🔐", "Authenticated WebTransport Sessions");
    ui.kv(
        &alice.principal().to_string(),
        &format!(
            "{}  session #{}  {}",
            ui.badge("READ+WRITE", COLOR_GREEN),
            alice.session_id(),
            ui.dim("(team member)")
        ),
    );
    ui.kv(
        &bob.principal().to_string(),
        &format!(
            "{}  session #{}  {}",
            ui.badge("READ+WRITE", COLOR_GREEN),
            bob.session_id(),
            ui.dim("(team member)")
        ),
    );
    ui.kv(
        &auditor.principal().to_string(),
        &format!(
            "{}  session #{}  {}",
            ui.badge("OBSERVE-ONLY", COLOR_BLUE),
            auditor.session_id(),
            ui.dim("(public room view)")
        ),
    );

    // 3. Demonstrate application-owned authorization outside ruthere.
    let denied = auditor
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("browser"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Observing),
            availability: FacetPatch::Set(WireAvailability::Available),
            focus: FacetPatch::Keep,
        })
        .await?;
    if let RpcResponse::Error { message, .. } = &denied {
        ui.kv(
            "auditor publish",
            &format!("{}  {message}", ui.badge("FORBIDDEN", COLOR_RED)),
        );
    }

    // 4. Alice publishes two resources under one subject with different visibility.
    let alice_laptop = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Editing),
            availability: FacetPatch::Set(WireAvailability::Busy),
            focus: FacetPatch::Set("design-review".to_owned()),
        })
        .await?;
    let alice_terminal = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("terminal"),
            visibility: WireVisibility::Restricted(RoomVisibility::TeamOnly(room.clone())),
            activity: FacetPatch::Set(WireActivity::Acting),
            availability: FacetPatch::Set(WireAvailability::Busy),
            focus: FacetPatch::Set("deploy-pipeline".to_owned()),
        })
        .await?;

    ui.section("📡", "Multi-Resource Publication & Initial Baselines");
    print_publish(
        &ui,
        "alice / laptop",
        "public",
        "design-review",
        &alice_laptop,
    );
    print_publish(
        &ui,
        "alice / terminal",
        "team-only",
        "deploy-pipeline",
        &alice_terminal,
    );

    // 5. Open AsyncWatcher streams for Bob (team member) and Auditor (public only).
    let room_scope = WatchScope::Context(room.clone());
    let mut bob_watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        bob.open_watch_transport().await?,
        room_scope.clone(),
        WireLimits::default(),
    );
    let mut auditor_watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        auditor.open_watch_transport().await?,
        room_scope.clone(),
        WireLimits::default(),
    );

    let bob_base = bob_watcher.step().await?;
    let aud_base = auditor_watcher.step().await?;
    print_watch_step(&ui, "bob watcher", bob_base, bob_watcher.replica().len());
    print_watch_step(
        &ui,
        "auditor watcher",
        aud_base,
        auditor_watcher.replica().len(),
    );

    // Server-authoritative roster projection for snapshot-oriented consumers.
    let roster = bob.observe_roster(room.clone()).await?;
    if let RpcResponse::Roster {
        observed_at,
        entries,
    } = &roster
    {
        ui.item(&format!(
            "authoritative roster for bob @ t={observed_at} ({} subject)",
            entries.len()
        ));
        for summary in entries {
            let headline = ui.headline(
                summary.availability.map(Into::into),
                summary.activity.map(Into::into),
            );
            let dominant = summary
                .dominant_resource
                .as_ref()
                .map_or_else(|| "none".to_owned(), ToString::to_string);
            ui.detail(
                &summary.subject.to_string(),
                &format!(
                    "{headline}  {}  ({} resources)",
                    ui.dim(&format!("dominant={dominant}")),
                    summary.resources.len()
                ),
            );
        }
    }

    // 6. Heartbeat coalescing + server-authoritative expiry.
    ui.section("💓", "Heartbeat Coalescing, Silent Expiry & Departure");
    clock.advance_to(40_000);
    let heartbeat = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Keep,
            availability: FacetPatch::Keep,
            focus: FacetPatch::Keep,
        })
        .await?;
    if let RpcResponse::Published {
        observed_at,
        expires_at,
        outcome,
        ..
    } = heartbeat
    {
        let tag = match outcome {
            PublishReceiptOutcome::Recorded => ui.badge("RECORDED", COLOR_CYAN),
            PublishReceiptOutcome::Refreshed => ui.badge("COALESCED", COLOR_GREEN),
            PublishReceiptOutcome::IgnoredStale => ui.badge("STALE", COLOR_YELLOW),
        };
        let exp = expires_at.map_or_else(|| "unchanged".to_owned(), |ts| ts.to_string());
        ui.kv(
            "alice / laptop @ t=40k",
            &format!("{tag}  observed={observed_at}, lease extended -> {exp}"),
        );
    }

    // Advance past the initial 61_000 lease: terminal expires silently, laptop survives.
    clock.advance_to(75_000);
    let expired_count = hub.expire_now();
    let bob_exp = bob_watcher.step().await?;
    // Auditor receives an empty cursor-advancing delta past the invisible terminal expiry.
    let _ = auditor_watcher.step().await?;
    ui.kv(
        "server expire @ t=75k",
        &format!(
            "{}  {expired_count} entry (terminal), refreshed laptop stays live on replicas",
            ui.badge("EXPIRED", COLOR_YELLOW)
        ),
    );
    print_watch_step(&ui, "bob watcher", bob_exp, bob_watcher.replica().len());

    // 7. Bob publishes and gracefully departs via explicit retraction.
    let _ = bob
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("workstation"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Presenting),
            availability: FacetPatch::Set(WireAvailability::Available),
            focus: FacetPatch::Set("demo".to_owned()),
        })
        .await?;
    let _ = bob_watcher.step().await?;
    let _ = auditor_watcher.step().await?;

    let retracted = bob
        .retract(room.clone(), ResourceId::new("workstation"))
        .await?;
    let bob_retract_delta = bob_watcher.step().await?;
    let _ = auditor_watcher.step().await?;
    if let RpcResponse::Retracted { sequence } = retracted {
        let seq_label = sequence.map_or_else(|| "none".to_owned(), |s| format!("#{s}"));
        ui.kv(
            "bob / workstation",
            &format!(
                "{}  graceful departure at seq {seq_label}",
                ui.badge("RETRACTED", COLOR_MAGENTA)
            ),
        );
    }
    print_watch_step(
        &ui,
        "bob watcher",
        bob_retract_delta,
        bob_watcher.replica().len(),
    );

    // 8. Disconnect + reconnect + incremental Resume (no baseline rebuild).
    ui.section(
        "🔌",
        "Disconnect, Incremental Resume & Retained-Gap Recovery",
    );
    bob.close();
    let bob_closed = bob_watcher.step().await?;
    print_watch_step(
        &ui,
        "bob disconnect",
        bob_closed,
        bob_watcher.replica().len(),
    );

    clock.advance_to(80_000);
    let _ = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Observing),
            availability: FacetPatch::Set(WireAvailability::Available),
            focus: FacetPatch::Set("triage".to_owned()),
        })
        .await?;
    let _ = auditor_watcher.step().await?;

    let bob_reconnected =
        PresenceClient::connect(&server.url(), server.cert_hash(), "tok-bob").await?;
    bob_watcher.replace_transport(bob_reconnected.open_watch_transport().await?);
    let bob_resumed = bob_watcher.step().await?;
    print_watch_step(&ui, "bob resume", bob_resumed, bob_watcher.replica().len());
    let resumed_activity = bob_watcher
        .replica()
        .snapshots()
        .first()
        .and_then(|s| s.activity());
    ui.detail("replica headline", &ui.activity(resumed_activity));

    // 9. Forced RetainedGap recovery after compaction while disconnected.
    bob_reconnected.close();
    let _ = bob_watcher.step().await?;

    clock.advance_to(85_000);
    let _ = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Editing),
            availability: FacetPatch::Set(WireAvailability::Busy),
            focus: FacetPatch::Set("post-compaction".to_owned()),
        })
        .await?;
    let _ = auditor_watcher.step().await?;
    let latest_seq = hub.last_sequence();
    let compacted = hub.compact_changes_through(latest_seq);
    ui.kv(
        "retained log compacted",
        &format!(
            "{}  pruned {compacted} change(s) through seq #{latest_seq}",
            ui.badge("COMPACTED", COLOR_YELLOW)
        ),
    );

    let bob_after_gap =
        PresenceClient::connect(&server.url(), server.cert_hash(), "tok-bob").await?;
    bob_watcher.replace_transport(bob_after_gap.open_watch_transport().await?);
    let gap_notice = bob_watcher.step().await?;
    let rebuilt_baseline = bob_watcher.step().await?;
    print_watch_step(
        &ui,
        "bob resume attempt",
        gap_notice,
        bob_watcher.replica().len(),
    );
    print_watch_step(
        &ui,
        "bob auto-resync",
        rebuilt_baseline,
        bob_watcher.replica().len(),
    );

    // 10. Dynamic permission widening triggers ScopeOrPolicyChanged and baseline rebuild.
    ui.section("🛡️", "Live Policy Promotion (ScopeOrPolicyChanged)");
    let _ = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("terminal"),
            visibility: WireVisibility::Restricted(RoomVisibility::TeamOnly(room.clone())),
            activity: FacetPatch::Set(WireActivity::Custom(1)),
            availability: FacetPatch::Set(WireAvailability::Busy),
            focus: FacetPatch::Set("release-v0.1".to_owned()),
        })
        .await?;
    // Auditor receives empty cursor-advancing delta for invisible TeamOnly publish.
    let _ = auditor_watcher.step().await?;
    assert_eq!(
        auditor_watcher.replica().len(),
        1,
        "auditor should only see public laptop before promotion"
    );
    ui.kv(
        "before promotion",
        &format!(
            "auditor sees 1 entry ({})",
            ui.dim("alice/terminal is team-only")
        ),
    );

    hub.update_grant(&auditor_id, |grant| {
        grant.team_rooms.insert(room.clone());
    });
    let policy_notice = auditor_watcher.step().await?;
    let widened_baseline = auditor_watcher.step().await?;
    assert_eq!(
        policy_notice,
        WatchStepOutcome::ResyncRequired(ResyncReason::ScopeOrPolicyChanged),
        "auditor must receive ScopeOrPolicyChanged upon grant promotion"
    );
    assert_eq!(
        auditor_watcher.replica().len(),
        2,
        "auditor must see both public laptop and TeamOnly terminal after promotion"
    );
    print_watch_step(
        &ui,
        "auditor invalidation",
        policy_notice,
        auditor_watcher.replica().len(),
    );
    print_watch_step(
        &ui,
        "auditor rebuilt view",
        widened_baseline,
        auditor_watcher.replica().len(),
    );

    // 11. Slow-consumer overflow + automatic fresh-generation recovery.
    ui.section("🌊", "Bounded Queue Backpressure (SlowConsumer Recovery)");
    let slow_clock = Arc::new(ManualClock::new(100));
    let slow_hub = Arc::new(PresenceHub::new(
        Arc::clone(&slow_clock),
        PresenceServerOptions {
            epoch: 10,
            lease_duration: 60_000,
            clock_domain: ClockDomain::MonotonicMillis,
            wire_limits: WireLimits {
                max_changes_per_batch: 1,
                ..WireLimits::default()
            },
            watch_queue_capacity: 1,
            max_frame_bytes: MAX_FRAME_BYTES,
            ..PresenceServerOptions::default()
        },
    ));
    slow_hub.register_token(
        "tok-alice",
        SessionGrant::new(alice_id.clone(), Capabilities::READ_WRITE).with_team_room(room.clone()),
    );
    let slow_server = NetworkedPresenceServer::start(Arc::clone(&slow_hub))?;
    let slow_client =
        PresenceClient::connect(&slow_server.url(), slow_server.cert_hash(), "tok-alice").await?;
    let mut slow_watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        slow_client.open_watch_transport().await?,
        room_scope,
        WireLimits {
            max_changes_per_batch: 1,
            ..WireLimits::default()
        },
    );
    let _ = slow_watcher.step().await?; // initial empty baseline

    // Disconnect, publish 2 updates, reconnect with capacity-1 queue & batch-size-1 -> SlowConsumer.
    slow_client.close();
    let _ = slow_watcher.step().await?;
    let pub_client =
        PresenceClient::connect(&slow_server.url(), slow_server.cert_hash(), "tok-alice").await?;
    for idx in 1..=2 {
        slow_clock.advance_by(10);
        let _ = pub_client
            .publish(PublishRequest {
                room: room.clone(),
                resource: ResourceId::new(format!("worker-{idx}")),
                visibility: WireVisibility::Public,
                activity: FacetPatch::Set(WireActivity::from(Activity::Acting)),
                availability: FacetPatch::Set(WireAvailability::from(Availability::Available)),
                focus: FacetPatch::Set(format!("job-{idx}")),
            })
            .await?;
    }
    slow_watcher.replace_transport(pub_client.open_watch_transport().await?);
    let overflow_step = slow_watcher.step().await?;
    let recovered_step = slow_watcher.step().await?;
    assert!(
        matches!(overflow_step, WatchStepOutcome::ResyncRequired(_)),
        "expected SlowConsumer resync"
    );
    ui.kv(
        "queue config",
        "capacity = 1 event, max_changes_per_batch = 1",
    );
    print_watch_step(
        &ui,
        "overflow signal",
        overflow_step,
        slow_watcher.replica().len(),
    );
    print_watch_step(
        &ui,
        "recovered baseline",
        recovered_step,
        slow_watcher.replica().len(),
    );

    alice.close();
    bob_after_gap.close();
    auditor.close();
    pub_client.close();
    server.shutdown().await;
    slow_server.shutdown().await;
    Ok(())
}

fn print_publish(ui: &Ui, label: &str, visibility: &str, focus: &str, resp: &RpcResponse) {
    if let RpcResponse::Published {
        observed_at,
        expires_at,
        sequence,
        ..
    } = resp
    {
        let seq = sequence.map_or_else(|| "none".to_owned(), |s| format!("#{s}"));
        let exp = expires_at.map_or_else(|| "none".to_owned(), |ts| ts.to_string());
        ui.item(label);
        ui.detail(
            "visibility",
            &format!(
                "{}  {}",
                ui.visibility(visibility),
                ui.dim(&format!("focus=\"{focus}\""))
            ),
        );
        ui.detail(
            "receipt",
            &format!(
                "{}  seq={seq}, t={observed_at}, expires={exp}",
                ui.badge("RECORDED", COLOR_GREEN)
            ),
        );
    }
}

fn print_watch_step(ui: &Ui, label: &str, outcome: WatchStepOutcome, replica_len: usize) {
    let summary = match outcome {
        WatchStepOutcome::BaselineApplied {
            position,
            snapshot_count,
        } => format!(
            "{}  epoch={} seq=#{}  {} {}",
            ui.badge("BASELINE", COLOR_GREEN),
            position.epoch,
            position.sequence,
            snapshot_count,
            if snapshot_count == 1 {
                "snapshot"
            } else {
                "snapshots"
            },
        ),
        WatchStepOutcome::DeltaApplied {
            position,
            applied_changes,
        } => format!(
            "{}  epoch={} seq=#{}  +{} change(s), replica={} live",
            ui.badge("DELTA", COLOR_CYAN),
            position.epoch,
            position.sequence,
            applied_changes,
            replica_len,
        ),
        WatchStepOutcome::DuplicateIgnored => ui.badge("DUPLICATE IGNORED", COLOR_BLUE),
        WatchStepOutcome::StaleEventIgnored => ui.badge("STALE IGNORED", COLOR_BLUE),
        WatchStepOutcome::ResyncRequired(reason) => {
            let detail = match reason {
                ResyncReason::RetainedGap {
                    requested_since,
                    retained_floor,
                    last_sequence,
                } => format!(
                    "RetainedGap (requested=#{requested_since}, floor=#{retained_floor}, head=#{last_sequence})"
                ),
                ResyncReason::EpochMismatch {
                    requested_epoch,
                    current_epoch,
                } => format!("EpochMismatch ({requested_epoch} -> {current_epoch})"),
                ResyncReason::SequenceDiscontinuity {
                    expected_sequence,
                    received_from,
                    received_to,
                } => format!(
                    "SequenceDiscontinuity (expected=#{expected_sequence}, got #{received_from}..=#{received_to})"
                ),
                ResyncReason::ScopeOrPolicyChanged => "ScopeOrPolicyChanged".to_owned(),
                ResyncReason::SlowConsumer => "SlowConsumer".to_owned(),
            };
            format!("{}  {detail}", ui.badge("RESYNC REQUIRED", COLOR_YELLOW))
        }
        WatchStepOutcome::StreamClosed => {
            format!(
                "{}  transport closed cleanly",
                ui.badge("CLOSED", COLOR_RED)
            )
        }
    };
    ui.kv(label, &summary);
}
