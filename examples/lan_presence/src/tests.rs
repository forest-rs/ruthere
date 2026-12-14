// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Unit and end-to-end integration tests for `examples/lan_presence`.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::Duration;

use example_webtransport::client::{
    ClientError, ClientTransportOptions, PresenceClient, Sha256Digest,
};
use example_webtransport::protocol::{
    FacetPatch, PublishReceiptOutcome, PublishRequest, RpcErrorCode, RpcResponse,
};
use example_webtransport::schema::{NetSchema, ResourceId, RoomId, RoomVisibility, StatusFacet};
use example_webtransport::server::{
    NetworkedPresenceServer, PresenceHub, PresenceServerOptions, RealTimeClock, fresh_server_epoch,
};
use ruthere::{Activity, Availability, WatchScope};
use ruthere_wire::v1::{ResyncReason, WireActivity, WireAvailability, WireVisibility};
use ruthere_wire::watch::{AsyncWatcher, WatchStepOutcome};
use ruthere_wire::{PROTOCOL_VERSION_V1, WireLimits};

use crate::discovery::{
    CandidateEndpoint, DiscoveryError, DiscoverySource, InterfaceScope, LocalDiscoveryRegistry,
    MdnsDiscovery, SERVICE_TYPE, ServiceAdvertisement, connect_candidate, connect_candidate_urls,
    format_sha256_hex, parse_candidate_from_txt, parse_sha256_hex, select_candidate,
};
use crate::ui::Ui;
use crate::{parse_cli_flags, parse_publish_args, run_publish};

#[test]
fn advertisement_validation_and_txt_privacy() {
    let adv = ServiceAdvertisement::new("studio-presence", 4433)
        .with_addresses(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    adv.validate().expect("valid advertisement passes");

    let txt: BTreeMap<String, String> = adv.txt_properties().into_iter().collect();
    assert_eq!(
        txt.keys().cloned().collect::<Vec<_>>(),
        vec!["caps", "transport", "v"],
        "TXT advertisement must carry ONLY minimal non-sensitive protocol metadata"
    );
    assert_eq!(txt["v"], PROTOCOL_VERSION_V1.to_string(), "v1 advertised");
    assert_eq!(txt["transport"], "webtransport", "transport advertised");

    // Invalid instance names, ports, and hostnames are rejected.
    let bad_dot = ServiceAdvertisement::new("bad.name", 4433);
    assert!(
        matches!(
            bad_dot.validate(),
            Err(DiscoveryError::InvalidAdvertisement(_))
        ),
        "dots in instance_name must be rejected"
    );
    let bad_port = ServiceAdvertisement::new("studio", 0);
    assert!(
        matches!(
            bad_port.validate(),
            Err(DiscoveryError::InvalidAdvertisement(_))
        ),
        "port 0 must be rejected"
    );

    // Malformed incoming TXT records are rejected cleanly.
    let mut missing_v = BTreeMap::new();
    missing_v.insert("transport".to_owned(), "webtransport".to_owned());
    assert!(
        parse_candidate_from_txt(
            &format!("peer.{SERVICE_TYPE}"),
            "peer.local.",
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            4433,
            &missing_v,
            DiscoverySource::Mdns,
        )
        .is_err(),
        "missing `v` key must be rejected"
    );

    let mut bad_v = BTreeMap::new();
    bad_v.insert("v".to_owned(), "not-a-number".to_owned());
    bad_v.insert("transport".to_owned(), "webtransport".to_owned());
    assert!(
        parse_candidate_from_txt(
            &format!("peer.{SERVICE_TYPE}"),
            "peer.local.",
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            4433,
            &bad_v,
            DiscoverySource::Mdns,
        )
        .is_err(),
        "non-numeric `v` must be rejected"
    );

    // Valid parsing ranks non-loopback IPv4 -> routable IPv6 -> loopback IPv4
    // -> loopback IPv6 -> link-local IPv6 and deduplicates addresses.
    let link_local = "fe80::1".parse::<IpAddr>().expect("valid link-local");
    let lan_v4 = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42));
    let routable_v6 = "fd00::42".parse::<IpAddr>().expect("valid ULA v6");
    let parsed = parse_candidate_from_txt(
        &format!("peer.{SERVICE_TYPE}"),
        "peer.local.",
        vec![
            link_local,
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            routable_v6,
            lan_v4,
            lan_v4,
        ],
        4433,
        &txt,
        DiscoverySource::Mdns,
    )
    .expect("valid TXT parses");
    assert_eq!(parsed.instance_name, "peer", "suffix stripped cleanly");
    assert_eq!(
        parsed.addresses,
        vec![
            lan_v4,
            routable_v6,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            link_local,
        ],
        "addresses must be deterministically ordered by dial preference"
    );
    assert_eq!(
        parsed.preferred_url(),
        "https://192.168.1.42:4433",
        "non-loopback IPv4 preferred first"
    );
}

#[test]
fn explicit_url_and_sha256_parsing() {
    let raw = Sha256Digest::new([0xab; 32]);
    let formatted = format_sha256_hex(&raw);
    let parsed_colons = parse_sha256_hex(&formatted).expect("colon hex parses");
    assert_eq!(parsed_colons, raw, "colon-separated SHA-256 round-trips");

    let plain: String = formatted.chars().filter(|c| *c != ':').collect();
    let parsed_plain = parse_sha256_hex(&plain).expect("plain 64-char hex parses");
    assert_eq!(parsed_plain, raw, "plain SHA-256 round-trips");

    assert!(
        parse_sha256_hex("deadbeef").is_err(),
        "short fingerprint must be rejected"
    );
    assert!(
        parse_sha256_hex(&"zz".repeat(32)).is_err(),
        "non-hex fingerprint must be rejected"
    );

    let v4 = CandidateEndpoint::from_explicit_url("https://127.0.0.1:4433").expect("v4 URL parses");
    assert_eq!(v4.source, DiscoverySource::Explicit, "marked explicit");
    assert_eq!(
        v4.preferred_url(),
        "https://127.0.0.1:4433",
        "v4 URL preserved"
    );

    let v6 = CandidateEndpoint::from_explicit_url("https://[::1]:4433").expect("v6 URL parses");
    assert_eq!(v6.preferred_url(), "https://[::1]:4433", "v6 URL preserved");

    assert!(
        CandidateEndpoint::from_explicit_url("http://127.0.0.1:4433").is_err(),
        "non-https URL must be rejected"
    );
    assert!(
        CandidateEndpoint::from_explicit_url("https://127.0.0.1:0").is_err(),
        "port 0 must be rejected"
    );
}

#[tokio::test]
async fn discovery_lists_candidates_and_rejects_untrusted_rogue_server() {
    let room = RoomId::new("eng-room");
    let studio_hub = Arc::new(PresenceHub::new(
        Arc::new(RealTimeClock::default()),
        PresenceServerOptions::default(),
    ));
    studio_hub.register_demo_tokens(&room);
    let studio = NetworkedPresenceServer::start(Arc::clone(&studio_hub)).expect("studio binds");

    let rogue_hub = Arc::new(PresenceHub::new(
        Arc::new(RealTimeClock::default()),
        PresenceServerOptions {
            epoch: 2,
            ..PresenceServerOptions::default()
        },
    ));
    rogue_hub.register_demo_tokens(&room);
    let rogue = NetworkedPresenceServer::start(Arc::clone(&rogue_hub)).expect("rogue binds");

    let registry = LocalDiscoveryRegistry::new();
    let studio_full = registry
        .advertise(&ServiceAdvertisement::for_bind_addr(
            "studio-presence",
            studio.addr(),
        ))
        .expect("studio registers");
    let _ = registry
        .advertise(&ServiceAdvertisement::for_bind_addr(
            "rogue-presence",
            rogue.addr(),
        ))
        .expect("rogue registers");
    let _ = registry
        .advertise(
            &ServiceAdvertisement::new("future-v2", 55_555)
                .with_addresses(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)])
                .with_protocol_version(2),
        )
        .expect("future v2 registers");

    let list = registry.list();
    assert_eq!(list.len(), 3, "all three candidates listed");
    assert_eq!(
        list.iter()
            .map(|c| c.instance_name.as_str())
            .collect::<Vec<_>>(),
        vec!["future-v2", "rogue-presence", "studio-presence"],
        "listing is deterministically sorted"
    );
    assert!(
        !select_candidate(&list, "future-v2")
            .expect("v2 found")
            .is_compatible(),
        "v2 candidate must be flagged incompatible"
    );

    // Connecting to rogue-presence with studio's pinned certificate MUST fail.
    let rogue_cand = select_candidate(&list, "rogue-presence").expect("rogue found");
    let rogue_err = connect_candidate(
        rogue_cand,
        studio.cert_hash(),
        "tok-alice",
        ClientTransportOptions::default(),
    )
    .await
    .expect_err("rogue server must fail TLS pinning");
    assert!(
        matches!(rogue_err, ClientError::Connect(_)),
        "expected Connect TLS pin failure, got {rogue_err:?}"
    );

    // Connecting to studio-presence with a bogus token MUST fail authentication.
    let studio_cand = select_candidate(&list, "studio-presence").expect("studio found");
    let auth_err = connect_candidate(
        studio_cand,
        studio.cert_hash(),
        "bad-token",
        ClientTransportOptions::default(),
    )
    .await
    .expect_err("unknown token must fail authentication");
    assert!(
        matches!(auth_err, ClientError::AuthenticationRejected(_)),
        "expected AuthenticationRejected, got {auth_err:?}"
    );

    registry.unregister(&studio_full);
    assert_eq!(
        registry.list().len(),
        2,
        "unregistered service disappears from list"
    );

    studio.shutdown().await;
    rogue.shutdown().await;
}

#[tokio::test]
async fn discovered_and_explicit_endpoints_deliver_identical_presence() {
    let room = RoomId::new("eng-room");
    let hub = Arc::new(PresenceHub::new(
        Arc::new(RealTimeClock::default()),
        PresenceServerOptions::default(),
    ));
    hub.register_demo_tokens(&room);
    let server = NetworkedPresenceServer::start(Arc::clone(&hub)).expect("server binds");

    let registry = LocalDiscoveryRegistry::new();
    let _ = registry
        .advertise(&ServiceAdvertisement::for_bind_addr(
            "studio-presence",
            server.addr(),
        ))
        .expect("advertises");

    let discovered = select_candidate(&registry.list(), "studio-presence")
        .expect("studio discovered")
        .clone();
    let explicit = CandidateEndpoint::from_explicit_url(&server.url()).expect("explicit parses");

    // Connect Alice & Bob via discovered endpoint, Auditor via explicit endpoint.
    let (_, alice) = connect_candidate(
        &discovered,
        server.cert_hash(),
        "tok-alice",
        ClientTransportOptions::default(),
    )
    .await
    .expect("alice connects via discovery");
    let (_, bob) = connect_candidate(
        &discovered,
        server.cert_hash(),
        "tok-bob",
        ClientTransportOptions::default(),
    )
    .await
    .expect("bob connects via discovery");
    let (_, auditor) = connect_candidate(
        &explicit,
        server.cert_hash(),
        "tok-auditor",
        ClientTransportOptions::default(),
    )
    .await
    .expect("auditor connects explicitly");

    let scope = WatchScope::Context(room.clone());
    let mut bob_watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        bob.open_watch_transport().await.expect("bob watch"),
        scope.clone(),
        WireLimits::default(),
    );
    let mut aud_watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        auditor.open_watch_transport().await.expect("auditor watch"),
        scope,
        WireLimits::default(),
    );
    let _ = bob_watcher.step().await.expect("bob empty baseline");
    let _ = aud_watcher.step().await.expect("auditor empty baseline");

    let pub1 = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Editing),
            availability: FacetPatch::Set(WireAvailability::Available),
            focus: FacetPatch::Set("lan-test".to_owned()),
        })
        .await
        .expect("public publish");
    assert!(
        matches!(
            pub1,
            RpcResponse::Published {
                outcome: PublishReceiptOutcome::Recorded,
                ..
            }
        ),
        "expected Recorded, got {pub1:?}"
    );

    let _ = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("terminal"),
            visibility: WireVisibility::Restricted(RoomVisibility::TeamOnly(room.clone())),
            activity: FacetPatch::Set(WireActivity::Acting),
            availability: FacetPatch::Set(WireAvailability::Busy),
            focus: FacetPatch::Set("private-ops".to_owned()),
        })
        .await
        .expect("team publish");

    // Advance both watchers through the two updates.
    while bob_watcher.replica().len() < 2 {
        let _ = bob_watcher.step().await.expect("bob delta");
    }
    let _ = aud_watcher.step().await.expect("auditor public delta");
    assert_eq!(bob_watcher.replica().len(), 2, "bob sees both resources");
    assert_eq!(
        aud_watcher.replica().len(),
        1,
        "auditor sees only public laptop"
    );

    let snap = &aud_watcher.replica().snapshots()[0];
    assert_eq!(
        snap.activity(),
        Some(Activity::Editing),
        "activity replicated"
    );
    assert_eq!(
        snap.availability(),
        Some(Availability::Available),
        "availability replicated"
    );
    assert_eq!(
        snap.extension_facets().next(),
        Some(&StatusFacet::Focus("lan-test".to_owned())),
        "extension facet replicated"
    );

    let roster = bob.observe_roster(room.clone()).await.expect("roster");
    assert!(
        matches!(roster, RpcResponse::Roster { ref entries, .. } if entries.len() == 1 && entries[0].resources.len() == 2),
        "bob roster aggregates both resources, got {roster:?}"
    );

    let _ = alice
        .retract(room, ResourceId::new("laptop"))
        .await
        .expect("retract laptop");
    let _ = bob_watcher.step().await.expect("bob retract delta");
    assert_eq!(bob_watcher.replica().len(), 1, "retracted entry removed");

    alice.close();
    bob.close();
    auditor.close();
    server.shutdown().await;
}

#[tokio::test]
async fn idle_watcher_survives_past_idle_timeout_and_receives_silent_lease_expiry() {
    // Regression test for Must-fix #1 (silent background lease expiry) and
    // Must-fix #2 (QUIC keepalives keeping idle watchers alive past the
    // transport idle timeout without extending presence leases).
    let room = RoomId::new("eng-room");
    let max_idle = Some(Duration::from_millis(350));
    let keep_alive = Some(Duration::from_millis(100));

    let hub = Arc::new(PresenceHub::new(
        Arc::new(RealTimeClock::default()),
        PresenceServerOptions {
            lease_duration: 700,
            max_idle_timeout: max_idle,
            keep_alive_interval: keep_alive,
            ..PresenceServerOptions::default()
        },
    ));
    hub.register_demo_tokens(&room);
    let server = NetworkedPresenceServer::start(Arc::clone(&hub)).expect("server binds");

    let client_opts = ClientTransportOptions {
        max_idle_timeout: max_idle,
        keep_alive_interval: keep_alive,
        ..ClientTransportOptions::default()
    };

    let alice = PresenceClient::connect_with_options(
        &server.url(),
        server.cert_hash(),
        "tok-alice",
        client_opts,
    )
    .await
    .expect("alice connects");
    let bob = PresenceClient::connect_with_options(
        &server.url(),
        server.cert_hash(),
        "tok-bob",
        client_opts,
    )
    .await
    .expect("bob connects");

    let mut bob_watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        bob.open_watch_transport().await.expect("bob watch"),
        WatchScope::Context(room.clone()),
        WireLimits::default(),
    );
    let _ = bob_watcher.step().await.expect("empty baseline");

    let _ = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Editing),
            availability: FacetPatch::Set(WireAvailability::Available),
            focus: FacetPatch::Set("short-lease".to_owned()),
        })
        .await
        .expect("alice publishes");

    let delta = bob_watcher
        .step()
        .await
        .expect("bob receives publish delta");
    assert!(
        matches!(delta, WatchStepOutcome::DeltaApplied { .. }),
        "expected publish delta, got {delta:?}"
    );
    assert_eq!(bob_watcher.replica().len(), 1, "bob has live entry");

    // Drop Alice so zero further RPC traffic enters the server. Wait for Bob's
    // watch stream to survive past the 350 ms QUIC idle timeout AND receive
    // the server-scheduled 700 ms lease expiry automatically.
    alice.close();
    let expired_step = tokio::time::timeout(Duration::from_secs(3), bob_watcher.step())
        .await
        .expect("idle watcher must receive silent expiry without incoming RPCs")
        .expect("watch stream must stay alive via QUIC keepalives");

    assert!(
        matches!(
            expired_step,
            WatchStepOutcome::DeltaApplied {
                applied_changes: 1,
                ..
            }
        ),
        "expected silent expiry DeltaApplied, got {expired_step:?}"
    );
    assert!(
        bob_watcher.replica().is_empty(),
        "expired entry must be removed from bob's replica"
    );
    assert_eq!(hub.live_entry_count(), 0, "server evicted expired entry");

    bob.close();
    server.shutdown().await;
}

#[tokio::test]
async fn bounded_admission_enforces_summary_and_frame_limits_in_lan_server() {
    // Regression test for Must-fix #3: LAN servers inherit bounded admission
    // for structural summary limits and frame-size ceilings.
    let room = RoomId::new("eng-room");
    let limits = WireLimits {
        max_snapshots_per_summary: 2,
        ..WireLimits::default()
    };
    let hub = Arc::new(PresenceHub::new(
        Arc::new(RealTimeClock::default()),
        PresenceServerOptions {
            wire_limits: limits,
            max_frame_bytes: 4_096,
            ..PresenceServerOptions::default()
        },
    ));
    hub.register_demo_tokens(&room);
    let server = NetworkedPresenceServer::start(Arc::clone(&hub)).expect("server binds");

    let alice =
        PresenceClient::connect_with_limit(&server.url(), server.cert_hash(), "tok-alice", 4_096)
            .await
            .expect("alice connects");
    let bob =
        PresenceClient::connect_with_limit(&server.url(), server.cert_hash(), "tok-bob", 4_096)
            .await
            .expect("bob connects");

    // First two resources fit within max_snapshots_per_summary = 2.
    for idx in 0..2 {
        let resp = alice
            .publish(PublishRequest {
                room: room.clone(),
                resource: ResourceId::new(format!("res-{idx}")),
                visibility: WireVisibility::Public,
                activity: FacetPatch::Set(WireActivity::Editing),
                availability: FacetPatch::Set(WireAvailability::Available),
                focus: FacetPatch::Set("ok".to_owned()),
            })
            .await
            .expect("publish RPC completes");
        assert!(
            matches!(
                resp,
                RpcResponse::Published {
                    outcome: PublishReceiptOutcome::Recorded,
                    ..
                }
            ),
            "resource {idx} must be admitted, got {resp:?}"
        );
    }

    // Third resource for the same subject violates max_snapshots_per_summary = 2.
    let overflow = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("res-2"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Editing),
            availability: FacetPatch::Set(WireAvailability::Available),
            focus: FacetPatch::Set("overflow".to_owned()),
        })
        .await
        .expect("overflow RPC completes");
    assert!(
        matches!(
            overflow,
            RpcResponse::Error {
                code: RpcErrorCode::LimitExceeded,
                ..
            }
        ),
        "exceeding max_snapshots_per_summary must return LimitExceeded, got {overflow:?}"
    );

    // Updating `res-0` with a 2,000-byte focus fits inside the 4 KiB frame
    // budget, while pushing `res-1` to 2,000 bytes as well fits in its own
    // publish RPC (~2.2 KiB) yet would push the aggregate baseline/roster past
    // 4,096 bytes — so server-side admission must reject it with LimitExceeded.
    let first_large = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("res-0"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Editing),
            availability: FacetPatch::Set(WireAvailability::Available),
            focus: FacetPatch::Set("x".repeat(2_000)),
        })
        .await
        .expect("first large RPC completes");
    assert!(
        matches!(
            first_large,
            RpcResponse::Published {
                outcome: PublishReceiptOutcome::Recorded,
                ..
            }
        ),
        "first 2 KiB resource fits within 4 KiB aggregate budget, got {first_large:?}"
    );

    let oversized = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("res-1"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Editing),
            availability: FacetPatch::Set(WireAvailability::Available),
            focus: FacetPatch::Set("y".repeat(2_000)),
        })
        .await
        .expect("second large RPC reaches server within frame limit");
    assert!(
        matches!(
            oversized,
            RpcResponse::Error {
                code: RpcErrorCode::LimitExceeded,
                ..
            }
        ),
        "aggregate baseline/roster overflow must return LimitExceeded, got {oversized:?}"
    );

    // Existing roster remains valid and decodes cleanly under the same limits.
    let roster = bob
        .observe_roster(room.clone())
        .await
        .expect("roster succeeds");
    match roster {
        RpcResponse::Roster { entries, .. } => {
            assert_eq!(entries.len(), 1, "one subject in roster");
            let canonical = entries[0]
                .clone()
                .try_into_canonical(&limits)
                .expect("admitted roster must satisfy WireLimits");
            assert_eq!(
                canonical.resources.len(),
                2,
                "only the 2 admitted resources present"
            );
        }
        other => panic!("expected Roster, got {other:?}"),
    }

    let mut fresh_watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        bob.open_watch_transport().await.expect("bob watch"),
        WatchScope::Context(room),
        limits,
    );
    let baseline = fresh_watcher.step().await.expect("fresh baseline succeeds");
    assert!(
        matches!(
            baseline,
            WatchStepOutcome::BaselineApplied {
                snapshot_count: 2,
                ..
            }
        ),
        "fresh watcher must synchronize cleanly, got {baseline:?}"
    );

    alice.close();
    bob.close();
    server.shutdown().await;
}

#[tokio::test]
async fn advertisement_matches_bind_socket_and_client_falls_back_across_candidate_urls() {
    // Regression test for Must-fix #4:
    // 1. Advertised addresses & interface scopes strictly match the listening socket.
    let v4_any = ServiceAdvertisement::for_bind_addr(
        "lan-v4",
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 4433)),
    );
    assert!(
        v4_any.uses_addr_auto(),
        "0.0.0.0 uses family-scoped addr_auto"
    );
    assert_eq!(
        v4_any.interface_scope,
        InterfaceScope::Ipv4Only,
        "0.0.0.0 must advertise IPv4 interfaces only"
    );
    v4_any.validate().expect("0.0.0.0 adv valid");

    let v6_any = ServiceAdvertisement::for_bind_addr(
        "lan-v6",
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, 4433)),
    );
    assert!(v6_any.uses_addr_auto(), ":: uses family-scoped addr_auto");
    assert_eq!(
        v6_any.interface_scope,
        InterfaceScope::Ipv6Only,
        ":: must advertise IPv6 interfaces only"
    );
    v6_any.validate().expect(":: adv valid");

    let specific_ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42));
    let specific =
        ServiceAdvertisement::for_bind_addr("lan-specific", SocketAddr::new(specific_ip, 4433));
    assert!(
        !specific.uses_addr_auto(),
        "specific bind IP must NOT enable cross-interface addr_auto"
    );
    assert_eq!(
        specific.addresses,
        vec![specific_ip],
        "specific bind advertises only the bound IP"
    );
    assert_eq!(
        specific.interface_scope,
        InterfaceScope::SpecificAddress(specific_ip),
        "specific bind restricts mDNS to that IP's interface"
    );
    specific.validate().expect("specific bind adv valid");

    let loopback = ServiceAdvertisement::for_bind_addr(
        "lan-loopback",
        SocketAddr::from((Ipv4Addr::LOCALHOST, 4433)),
    );
    assert!(!loopback.uses_addr_auto(), "loopback bind uses explicit IP");
    assert_eq!(
        loopback.interface_scope,
        InterfaceScope::LoopbackV4Only,
        "loopback bind restricts to LoopbackV4"
    );
    loopback.validate().expect("loopback adv valid");

    // 2. Multi-URL candidate dialing falls back past an unreachable first URL
    //    and connects cleanly to the next reachable URL.
    let room = RoomId::new("eng-room");
    let hub = Arc::new(PresenceHub::new(
        Arc::new(RealTimeClock::default()),
        PresenceServerOptions::default(),
    ));
    hub.register_demo_tokens(&room);
    let server = NetworkedPresenceServer::start(Arc::clone(&hub)).expect("server binds");

    // Reserve an unused loopback UDP port without any WebTransport listener so
    // the first candidate URL fails quickly (or times out within 300 ms).
    let dead_socket =
        UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).expect("reserve unused port");
    let dead_port = dead_socket.local_addr().expect("dead local addr").port();
    drop(dead_socket);
    let dead_url = format!("https://127.0.0.1:{dead_port}");
    let live_url = server.url();

    let fast_opts = ClientTransportOptions {
        connect_timeout: Some(Duration::from_millis(300)),
        ..ClientTransportOptions::default()
    };
    let (connected_url, client) = connect_candidate_urls(
        &[dead_url, live_url.clone()],
        server.cert_hash(),
        "tok-alice",
        fast_opts,
    )
    .await
    .expect("fallback to second candidate URL must succeed");
    assert_eq!(
        connected_url, live_url,
        "connected URL must report the reachable fallback endpoint"
    );
    assert_eq!(client.principal().0, "alice", "authenticated as alice");

    // An authentication rejection on the verified server must stop immediately
    // and return AuthenticationRejected rather than masking it as Connect.
    let auth_err = connect_candidate_urls(
        &[live_url, format!("https://127.0.0.1:{dead_port}")],
        server.cert_hash(),
        "wrong-token",
        fast_opts,
    )
    .await
    .expect_err("invalid token must fail");
    assert!(
        matches!(auth_err, ClientError::AuthenticationRejected(_)),
        "expected immediate AuthenticationRejected, got {auth_err:?}"
    );

    client.close();
    server.shutdown().await;
}

#[tokio::test]
async fn cli_publish_error_returns_err_and_status_alias_and_unknown_flags_validated() {
    // Regression test for Should-fix #1:
    // - `--status` works as an alias for `--focus`
    // - unknown flags are rejected rather than silently ignored
    // - `run_publish` returns `Err` when the server rejects a publication
    let fp = format_sha256_hex(&Sha256Digest::new([0x11; 32]));
    let with_status = vec![
        "--endpoint".to_owned(),
        "https://127.0.0.1:4433".to_owned(),
        "--cert-sha256".to_owned(),
        fp.clone(),
        "--token".to_owned(),
        "tok-alice".to_owned(),
        "--status".to_owned(),
        "pairing".to_owned(),
    ];
    let parsed = parse_publish_args(&with_status).expect("--status alias parses");
    assert_eq!(
        parsed.request.focus,
        FacetPatch::Set("pairing".to_owned()),
        "--status must populate the Focus extension facet"
    );

    let unknown = vec!["--not-a-flag".to_owned(), "value".to_owned()];
    assert!(
        parse_cli_flags(&unknown, &["--room"], &[]).is_err(),
        "unknown flags must be rejected"
    );

    // Missing option value followed by another flag must be rejected rather
    // than silently consuming the next flag as a value.
    let missing_val_before_flag = vec!["--name".to_owned(), "--no-mdns".to_owned()];
    assert!(
        parse_cli_flags(&missing_val_before_flag, &["--name"], &["--no-mdns"]).is_err(),
        "`--name --no-mdns` must reject missing value for `--name`"
    );
    let missing_val_at_end = vec!["--name".to_owned()];
    assert!(
        parse_cli_flags(&missing_val_at_end, &["--name"], &[]).is_err(),
        "trailing `--name` without value must be rejected"
    );

    // Live rejected publication (`tok-auditor` lacks publish capability) must
    // return Err rather than Ok(()).
    let room = RoomId::new("eng-room");
    let hub = Arc::new(PresenceHub::new(
        Arc::new(RealTimeClock::default()),
        PresenceServerOptions::default(),
    ));
    hub.register_demo_tokens(&room);
    let server = NetworkedPresenceServer::start(Arc::clone(&hub)).expect("server binds");

    let server_fp = format_sha256_hex(&server.cert_hash());
    let args = vec![
        "--endpoint".to_owned(),
        server.url(),
        "--cert-sha256".to_owned(),
        server_fp,
        "--token".to_owned(),
        "tok-auditor".to_owned(),
        "--room".to_owned(),
        "eng-room".to_owned(),
        "--resource".to_owned(),
        "cli".to_owned(),
        "--status".to_owned(),
        "unauthorized".to_owned(),
    ];
    let ui = Ui::detect();
    let err = run_publish(&ui, &args)
        .await
        .expect_err("server-rejected publication must return non-zero CLI error");
    assert!(
        err.to_string().contains("Forbidden"),
        "error message should report Forbidden rejection, got: {err}"
    );

    server.shutdown().await;
}

#[tokio::test]
async fn bounded_retained_window_compacts_history_and_triggers_retained_gap_resync() {
    // Regression test for Should-fix #3: long-running servers bound retained
    // history automatically, exercising RetainedGap resynchronization cleanly.
    let room = RoomId::new("eng-room");
    let hub = Arc::new(PresenceHub::new(
        Arc::new(RealTimeClock::default()),
        PresenceServerOptions {
            max_retained_changes: Some(2),
            ..PresenceServerOptions::default()
        },
    ));
    hub.register_demo_tokens(&room);
    let server = NetworkedPresenceServer::start(Arc::clone(&hub)).expect("server binds");

    let alice = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-alice")
        .await
        .expect("alice connects");
    let bob = PresenceClient::connect(&server.url(), server.cert_hash(), "tok-bob")
        .await
        .expect("bob connects");

    // Bob establishes an initial baseline at seq #1, then disconnects.
    let _ = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("res-0"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Editing),
            availability: FacetPatch::Set(WireAvailability::Available),
            focus: FacetPatch::Set("step-0".to_owned()),
        })
        .await
        .expect("publish 0");

    let mut bob_watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        bob.open_watch_transport().await.expect("bob watch 1"),
        WatchScope::Context(room.clone()),
        WireLimits::default(),
    );
    let base = bob_watcher.step().await.expect("bob baseline");
    assert!(
        matches!(
            base,
            WatchStepOutcome::BaselineApplied {
                snapshot_count: 1,
                ..
            }
        ),
        "bob receives baseline at seq #1, got {base:?}"
    );

    // Publish 5 more changes while Bob's watch stream is disconnected; with a
    // 2-change retained window, sequence #1 is compacted automatically.
    for idx in 1..=5 {
        let _ = alice
            .publish(PublishRequest {
                room: room.clone(),
                resource: ResourceId::new(format!("res-{idx}")),
                visibility: WireVisibility::Public,
                activity: FacetPatch::Set(WireActivity::Editing),
                availability: FacetPatch::Set(WireAvailability::Available),
                focus: FacetPatch::Set(format!("step-{idx}")),
            })
            .await
            .expect("publish");
    }

    assert!(
        hub.retained_floor_sequence() >= 4,
        "retained floor must advance automatically with window=2, got {}",
        hub.retained_floor_sequence()
    );

    // Reconnect Bob on a fresh watch stream; Resume from seq #1 must trigger
    // RetainedGap and rebuild cleanly to all 6 live entries.
    bob_watcher.replace_transport(bob.open_watch_transport().await.expect("bob watch 2"));
    let resync = bob_watcher.step().await.expect("bob sees RetainedGap");
    assert!(
        matches!(
            resync,
            WatchStepOutcome::ResyncRequired(ResyncReason::RetainedGap { .. })
        ),
        "expected RetainedGap resync, got {resync:?}"
    );
    let rebuilt = bob_watcher.step().await.expect("bob rebuilds baseline");
    assert!(
        matches!(
            rebuilt,
            WatchStepOutcome::BaselineApplied {
                snapshot_count: 6,
                ..
            }
        ),
        "bob must recover all 6 entries after RetainedGap, got {rebuilt:?}"
    );

    alice.close();
    bob.close();
    server.shutdown().await;
}

#[tokio::test]
async fn explicit_hostname_dials_both_ipv4_and_ipv6_listeners() {
    // Regression test: `https://localhost:<port>` must resolve candidate
    // addresses, match the client UDP socket family to each resolved address,
    // and fall back across address families for both IPv4 and IPv6 listeners.
    let room = RoomId::new("eng-room");

    // 1. Server bound to IPv4 loopback (`127.0.0.1`).
    let v4_hub = Arc::new(PresenceHub::new(
        Arc::new(RealTimeClock::default()),
        PresenceServerOptions::default(),
    ));
    v4_hub.register_demo_tokens(&room);
    let v4_server = NetworkedPresenceServer::start_bound(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        Arc::clone(&v4_hub),
        &[],
    )
    .expect("IPv4 server binds");

    let v4_host_url = format!("https://localhost:{}", v4_server.addr().port());
    let v4_candidate =
        CandidateEndpoint::from_explicit_url(&v4_host_url).expect("localhost URL parses");
    let (_, v4_client) = connect_candidate(
        &v4_candidate,
        v4_server.cert_hash(),
        "tok-alice",
        ClientTransportOptions::default(),
    )
    .await
    .expect("`https://localhost:<port>` must connect to IPv4 listener");
    assert_eq!(v4_client.principal().0, "alice", "authenticated on IPv4");
    v4_client.close();
    v4_server.shutdown().await;

    // 2. Server bound to IPv6 loopback (`::1`).
    let v6_hub = Arc::new(PresenceHub::new(
        Arc::new(RealTimeClock::default()),
        PresenceServerOptions::default(),
    ));
    v6_hub.register_demo_tokens(&room);
    let v6_server = NetworkedPresenceServer::start_bound(
        SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
        Arc::clone(&v6_hub),
        &[],
    )
    .expect("IPv6 server binds");

    let v6_host_url = format!("https://localhost:{}", v6_server.addr().port());
    let v6_candidate =
        CandidateEndpoint::from_explicit_url(&v6_host_url).expect("localhost URL parses");
    let (_, v6_client) = connect_candidate(
        &v6_candidate,
        v6_server.cert_hash(),
        "tok-bob",
        ClientTransportOptions::default(),
    )
    .await
    .expect("`https://localhost:<port>` must connect to IPv6 listener");
    assert_eq!(v6_client.principal().0, "bob", "authenticated on IPv6");
    v6_client.close();
    v6_server.shutdown().await;
}

#[tokio::test]
async fn fresh_restart_epoch_triggers_epoch_mismatch_resync() {
    let epoch1 = fresh_server_epoch();
    let epoch2 = fresh_server_epoch();
    assert!(
        epoch2 > epoch1,
        "consecutive server restarts must generate strictly increasing epochs ({epoch1} vs {epoch2})"
    );

    let room = RoomId::new("eng-room");
    let hub1 = Arc::new(PresenceHub::new(
        Arc::new(RealTimeClock::default()),
        PresenceServerOptions {
            epoch: epoch1,
            ..PresenceServerOptions::default()
        },
    ));
    hub1.register_demo_tokens(&room);
    let server1 = NetworkedPresenceServer::start(Arc::clone(&hub1)).expect("server1 binds");

    let bob1 = PresenceClient::connect(&server1.url(), server1.cert_hash(), "tok-bob")
        .await
        .expect("bob connects to server1");
    let mut watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        bob1.open_watch_transport().await.expect("bob watch 1"),
        WatchScope::Context(room.clone()),
        WireLimits::default(),
    );
    let _ = watcher.step().await.expect("initial baseline");
    bob1.close();
    server1.shutdown().await;

    // Restart with a fresh epoch; resuming from epoch1 must produce EpochMismatch.
    let hub2 = Arc::new(PresenceHub::new(
        Arc::new(RealTimeClock::default()),
        PresenceServerOptions {
            epoch: epoch2,
            ..PresenceServerOptions::default()
        },
    ));
    hub2.register_demo_tokens(&room);
    let server2 = NetworkedPresenceServer::start(Arc::clone(&hub2)).expect("server2 binds");

    let bob2 = PresenceClient::connect(&server2.url(), server2.cert_hash(), "tok-bob")
        .await
        .expect("bob connects to server2");
    watcher.replace_transport(bob2.open_watch_transport().await.expect("bob watch 2"));
    let resync = watcher.step().await.expect("bob receives EpochMismatch");
    assert!(
        matches!(
            resync,
            WatchStepOutcome::ResyncRequired(ResyncReason::EpochMismatch {
                requested_epoch,
                current_epoch,
            }) if requested_epoch == epoch1 && current_epoch == epoch2
        ),
        "expected EpochMismatch({epoch1} -> {epoch2}), got {resync:?}"
    );
    let rebuilt = watcher.step().await.expect("bob rebuilds baseline");
    assert!(
        matches!(rebuilt, WatchStepOutcome::BaselineApplied { .. }),
        "expected BaselineApplied after EpochMismatch, got {rebuilt:?}"
    );

    bob2.close();
    server2.shutdown().await;
}

#[tokio::test]
#[ignore = "requires local LAN/loopback mDNS multicast; run with `cargo test -p lan_presence -- --ignored`"]
async fn mdns_daemon_register_and_browse_roundtrip() {
    let mdns = MdnsDiscovery::new().expect("mDNS daemon starts");
    let adv = ServiceAdvertisement::for_bind_addr(
        "lan-test-node",
        SocketAddr::from((Ipv4Addr::LOCALHOST, 49_152)),
    );
    let reg = mdns.advertise(&adv).expect("mDNS service registers");

    let discovered = mdns
        .browse(Duration::from_millis(1_500))
        .await
        .expect("mDNS browse completes");
    let found = select_candidate(&discovered, "lan-test-node")
        .expect("registered mDNS service must be discovered");
    assert_eq!(found.port, 49_152, "discovered port matches advertisement");
    assert!(found.is_compatible(), "discovered service is v1 compatible");
    assert_eq!(found.source, DiscoverySource::Mdns, "discovered via mDNS");
    assert_eq!(
        found.addresses,
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        "loopback-bound advertisement must advertise only 127.0.0.1"
    );

    reg.unregister();
    mdns.shutdown();
}
