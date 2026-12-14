// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Optional LAN service discovery (`_ruthere._udp.local.`) paired with
//! certificate-pinned, authenticated WebTransport presence over `ruthere` and
//! `ruthere_wire`.
//!
//! Subcommands:
//! - `demo` (default): self-contained local walkthrough demonstrating discovery,
//!   listing, untrusted-rogue rejection, authenticated presence, and explicit
//!   endpoint fallback.
//! - `list`: browse `_ruthere._udp.local.` on the LAN and print discovered
//!   candidate services.
//! - `serve`: run a live WebTransport presence server (with `next_expiry()`
//!   lease scheduling, QUIC keepalives, bounded admission, and sliding
//!   retained-history compaction) and advertise it on the LAN via mDNS/DNS-SD.
//! - `watch`: connect to a discovered `--service` or explicit `--endpoint`
//!   using out-of-band `--cert-sha256` + `--token` and stream live presence.
//! - `publish`: publish one presence update to a discovered or explicit server.

mod discovery;
mod ui;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::env;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use example_webtransport::client::{ClientTransportOptions, WebTransportWatchTransport};
use example_webtransport::protocol::{
    FacetPatch, PublishReceiptOutcome, PublishRequest, RpcResponse,
};
use example_webtransport::schema::{NetSchema, ResourceId, RoomId, RoomVisibility, StatusFacet};
use example_webtransport::server::{
    NetworkedPresenceServer, PresenceHub, PresenceServerOptions, RealTimeClock, fresh_server_epoch,
};
use ruthere::WatchScope;
use ruthere_wire::WireLimits;
use ruthere_wire::v1::{ResyncReason, WireActivity, WireAvailability, WireVisibility};
use ruthere_wire::watch::{AsyncWatcher, WatchStepOutcome};

use crate::discovery::{
    CandidateEndpoint, LocalDiscoveryRegistry, MdnsDiscovery, MdnsRegistration, SERVICE_TYPE,
    ServiceAdvertisement, connect_candidate, format_sha256_hex, parse_sha256_hex, select_candidate,
};
use crate::ui::{COLOR_BLUE, COLOR_CYAN, COLOR_GREEN, COLOR_MAGENTA, COLOR_RED, COLOR_YELLOW, Ui};

/// Default sliding window of retained changes for long-running `serve` servers.
const DEFAULT_RETAINED_WINDOW: u64 = 256;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let ui = Ui::detect();
    let args: Vec<String> = env::args().skip(1).collect();

    let Some(cmd) = args.first().map(String::as_str) else {
        return run_demo(&ui).await;
    };

    match cmd {
        "demo" => {
            let _ = parse_cli_flags(&args[1..], &[], &[])?;
            run_demo(&ui).await
        }
        "list" => run_list(&ui, &args[1..]).await,
        "serve" => run_serve(&ui, &args[1..]).await,
        "watch" => run_watch(&ui, &args[1..]).await,
        "publish" => run_publish(&ui, &args[1..]).await,
        "-h" | "--help" | "help" => {
            print_usage(&ui);
            Ok(())
        }
        other => {
            eprintln!("unknown subcommand `{other}`\n");
            print_usage(&ui);
            Err(format!("unknown subcommand `{other}`").into())
        }
    }
}

fn print_usage(ui: &Ui) {
    ui.banner("📡", "Ruthere LAN Presence CLI");
    ui.kv(
        "demo",
        "run self-contained local discovery + WebTransport demo (default)",
    );
    ui.kv(
        "list",
        "browse `_ruthere._udp.local.` on the LAN [--timeout-ms 2000]",
    );
    ui.kv(
        "serve",
        "start LAN server [--name studio-presence] [--port 0] [--bind 0.0.0.0] [--room eng-room] [--epoch N] [--lease-ms 60000] [--retained-window 256] [--no-mdns]",
    );
    ui.kv(
        "watch",
        "watch room (--service NAME | --endpoint URL) --cert-sha256 HEX --token TOK [--room eng-room] [--timeout-ms 2000]",
    );
    ui.kv(
        "publish",
        "publish presence (--service NAME | --endpoint URL) --cert-sha256 HEX --token TOK [--room R] [--resource RES] [--visibility public|team-only|private] [--activity A] [--availability V] [--focus TEXT | --status TEXT]",
    );
}

async fn run_demo(ui: &Ui) -> Result<(), Box<dyn std::error::Error>> {
    let room = RoomId::new("eng-room");

    // 1. Start a legitimate server AND a rogue server with a different TLS cert.
    let studio_hub = Arc::new(PresenceHub::new(
        Arc::new(RealTimeClock::default()),
        PresenceServerOptions {
            epoch: 1,
            max_retained_changes: Some(DEFAULT_RETAINED_WINDOW),
            ..PresenceServerOptions::default()
        },
    ));
    studio_hub.register_demo_tokens(&room);
    let studio_server = NetworkedPresenceServer::start(Arc::clone(&studio_hub))?;

    let rogue_hub = Arc::new(PresenceHub::new(
        Arc::new(RealTimeClock::default()),
        PresenceServerOptions {
            epoch: 99,
            max_retained_changes: Some(DEFAULT_RETAINED_WINDOW),
            ..PresenceServerOptions::default()
        },
    ));
    rogue_hub.register_demo_tokens(&room);
    let rogue_server = NetworkedPresenceServer::start(Arc::clone(&rogue_hub))?;

    let studio_fp = format_sha256_hex(&studio_server.cert_hash());
    let rogue_fp = format_sha256_hex(&rogue_server.cert_hash());

    ui.banner("📡", "LAN Presence Discovery & Trust Boundary Demo");
    ui.kv("service type", SERVICE_TYPE);
    ui.kv("trusted server", &studio_server.url());
    ui.kv("trusted cert sha256", &studio_fp);
    ui.kv("rogue server", &rogue_server.url());
    ui.kv("rogue cert sha256", &rogue_fp);

    // 2. Advertise minimal non-sensitive metadata (v=1, transport, caps) and list candidates.
    let registry = LocalDiscoveryRegistry::new();
    let studio_adv = ServiceAdvertisement::for_bind_addr("studio-presence", studio_server.addr());
    let rogue_adv = ServiceAdvertisement::for_bind_addr("rogue-presence", rogue_server.addr());
    registry.advertise(&studio_adv)?;
    registry.advertise(&rogue_adv)?;

    let candidates = registry.list();
    ui.section("🔎", "Discovered LAN Candidates (List View)");
    ui.print_candidates(&candidates);
    ui.kv(
        "privacy guarantee",
        &format!(
            "{}  TXT carries only `v`, `transport`, `caps` (no presence or secrets)",
            ui.badge("MINIMAL TXT", COLOR_BLUE)
        ),
    );

    // 3. Demonstrate that discovery NEVER establishes trust.
    ui.section("🛡️", "Trust Boundary Verification (Discovery != Trust)");
    let rogue_candidate = select_candidate(&candidates, "rogue-presence")?;
    let rogue_err = connect_candidate(
        rogue_candidate,
        studio_server.cert_hash(),
        "tok-alice",
        ClientTransportOptions::default(),
    )
    .await
    .expect_err("rogue cert must fail SHA-256 pinning");
    ui.kv(
        "rogue-presence + pin",
        &format!(
            "{}  rejected mismatched TLS certificate ({})",
            ui.badge("REJECTED", COLOR_RED),
            ui.dim(&rogue_err.to_string())
        ),
    );

    let studio_candidate = select_candidate(&candidates, "studio-presence")?;
    let bad_tok_err = connect_candidate(
        studio_candidate,
        studio_server.cert_hash(),
        "invalid-token",
        ClientTransportOptions::default(),
    )
    .await
    .expect_err("invalid token must fail auth");
    ui.kv(
        "studio + bad token",
        &format!("{}  ({bad_tok_err})", ui.badge("REJECTED", COLOR_RED)),
    );

    // 4. Connect verified clients to the discovered endpoint and stream presence.
    ui.section("🔐", "Authenticated Presence via Discovered Endpoint");
    let (_, alice) = connect_candidate(
        studio_candidate,
        studio_server.cert_hash(),
        "tok-alice",
        ClientTransportOptions::default(),
    )
    .await?;
    let (_, bob) = connect_candidate(
        studio_candidate,
        studio_server.cert_hash(),
        "tok-bob",
        ClientTransportOptions::default(),
    )
    .await?;
    ui.kv(
        "connected peers",
        &format!(
            "{}  {} (sid={}), {} (sid={}) @ epoch {}",
            ui.badge("VERIFIED", COLOR_GREEN),
            alice.principal(),
            alice.session_id(),
            bob.principal(),
            bob.session_id(),
            bob.server_epoch(),
        ),
    );

    let scope = WatchScope::Context(room.clone());
    let mut bob_watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        bob.open_watch_transport().await?,
        scope.clone(),
        WireLimits::default(),
    );
    let _ = bob_watcher.step().await?;

    let pub_public = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("laptop"),
            visibility: WireVisibility::Public,
            activity: FacetPatch::Set(WireActivity::Editing),
            availability: FacetPatch::Set(WireAvailability::Available),
            focus: FacetPatch::Set("lan-collab".to_owned()),
        })
        .await?;
    let pub_team = alice
        .publish(PublishRequest {
            room: room.clone(),
            resource: ResourceId::new("terminal"),
            visibility: WireVisibility::Restricted(RoomVisibility::TeamOnly(room.clone())),
            activity: FacetPatch::Set(WireActivity::Acting),
            availability: FacetPatch::Set(WireAvailability::Busy),
            focus: FacetPatch::Set("build-watch".to_owned()),
        })
        .await?;
    while bob_watcher.replica().len() < 2 {
        let _ = bob_watcher.step().await?;
    }
    print_receipt(ui, "alice / laptop (public)", &pub_public);
    print_receipt(ui, "alice / terminal (team)", &pub_team);
    let bob_pos = bob_watcher.replica().position().unwrap_or_default();
    ui.kv(
        "bob incremental watch",
        &format!(
            "{}  epoch={} seq=#{}  replica has {} live snapshots",
            ui.badge("SYNCED", COLOR_CYAN),
            bob_pos.epoch,
            bob_pos.sequence,
            bob_watcher.replica().len()
        ),
    );

    // 5. Connect via explicit endpoint URL (bypassing discovery completely).
    ui.section("🎯", "Explicit Endpoint Fallback (Zero Multicast Required)");
    let explicit = CandidateEndpoint::from_explicit_url(&studio_server.url())?;
    let (explicit_url, auditor) = connect_candidate(
        &explicit,
        studio_server.cert_hash(),
        "tok-auditor",
        ClientTransportOptions::default(),
    )
    .await?;
    let mut auditor_watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        auditor.open_watch_transport().await?,
        scope,
        WireLimits::default(),
    );
    let aud_base = auditor_watcher.step().await?;
    assert!(
        matches!(
            aud_base,
            WatchStepOutcome::BaselineApplied {
                snapshot_count: 1,
                ..
            }
        ),
        "auditor should see only alice's public laptop"
    );
    ui.kv(
        "explicit endpoint",
        &format!(
            "{explicit_url}  via={}  auditor sees {} public snapshot (team entry hidden)",
            explicit.source,
            auditor_watcher.replica().len()
        ),
    );

    if let RpcResponse::Roster {
        observed_at,
        entries,
    } = bob.observe_roster(room.clone()).await?
    {
        ui.item(&format!(
            "authoritative roster for bob @ t={observed_at} ({} subject)",
            entries.len()
        ));
        for summary in &entries {
            ui.detail(
                &summary.subject.to_string(),
                &format!(
                    "{}  ({} resources)",
                    ui.headline(
                        summary.availability.map(Into::into),
                        summary.activity.map(Into::into),
                    ),
                    summary.resources.len()
                ),
            );
        }
    }

    let _ = alice.retract(room, ResourceId::new("terminal")).await?;
    alice.close();
    bob.close();
    auditor.close();
    studio_server.shutdown().await;
    rogue_server.shutdown().await;
    Ok(())
}

async fn run_list(ui: &Ui, args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let flags = parse_cli_flags(args, &["--timeout-ms"], &[])?;
    let timeout_ms: u64 = flags
        .value("--timeout-ms")
        .map(str::parse::<u64>)
        .transpose()?
        .unwrap_or(2_000);

    ui.banner("🔎", "LAN Ruthere Service Discovery (list)");
    ui.kv("service type", SERVICE_TYPE);
    ui.kv("browse window", &format!("{timeout_ms} ms"));

    let mdns = MdnsDiscovery::new()?;
    let candidates = mdns.browse(Duration::from_millis(timeout_ms)).await?;
    mdns.shutdown();

    ui.section("📋", "Discovered Services");
    ui.print_candidates(&candidates);
    if candidates.is_empty() {
        ui.kv(
            "tip",
            "start a server with `cargo run -p lan_presence -- serve` or connect directly via `--endpoint`",
        );
    } else {
        ui.kv(
            "trust reminder",
            "verify `--cert-sha256` and `--token` out of band before connecting",
        );
    }
    Ok(())
}

async fn run_serve(ui: &Ui, args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let flags = parse_cli_flags(
        args,
        &[
            "--name",
            "--port",
            "--bind",
            "--room",
            "--epoch",
            "--lease-ms",
            "--retained-window",
        ],
        &["--no-mdns"],
    )?;
    let name = flags.value("--name").unwrap_or("studio-presence");
    let port: u16 = flags
        .value("--port")
        .map(str::parse::<u16>)
        .transpose()?
        .unwrap_or(0);
    let bind_ip: IpAddr = flags
        .value("--bind")
        .map(str::parse::<IpAddr>)
        .transpose()?
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    let room = RoomId::new(flags.value("--room").unwrap_or("eng-room"));
    let epoch: u64 = flags
        .value("--epoch")
        .map(str::parse::<u64>)
        .transpose()?
        .unwrap_or_else(fresh_server_epoch);
    let lease_ms: u64 = flags
        .value("--lease-ms")
        .map(str::parse::<u64>)
        .transpose()?
        .unwrap_or(60_000);
    let retained_window: u64 = flags
        .value("--retained-window")
        .map(str::parse::<u64>)
        .transpose()?
        .unwrap_or(DEFAULT_RETAINED_WINDOW);
    let no_mdns = flags.has("--no-mdns");

    let hub = Arc::new(PresenceHub::new(
        Arc::new(RealTimeClock::default()),
        PresenceServerOptions {
            epoch,
            lease_duration: lease_ms,
            max_retained_changes: Some(retained_window),
            ..PresenceServerOptions::default()
        },
    ));
    hub.register_demo_tokens(&room);
    let server = NetworkedPresenceServer::start_bound(
        SocketAddr::new(bind_ip, port),
        Arc::clone(&hub),
        &[],
    )?;
    let fp = format_sha256_hex(&server.cert_hash());

    let mut mdns_handle: Option<(MdnsDiscovery, MdnsRegistration)> = None;
    if !no_mdns {
        let adv = ServiceAdvertisement::for_bind_addr(name, server.addr());
        match MdnsDiscovery::new().and_then(|mdns| {
            let reg = mdns.advertise(&adv)?;
            Ok((mdns, reg))
        }) {
            Ok(pair) => {
                mdns_handle = Some(pair);
            }
            Err(err) => {
                eprintln!(
                    "warning: mDNS advertisement unavailable ({err}); serving explicit endpoints only"
                );
            }
        }
    }

    ui.banner("📡", "Ruthere LAN Presence Server");
    ui.kv("instance name", name);
    ui.kv("bound socket", &server.addr().to_string());
    ui.kv("local endpoint", &server.url());
    ui.kv("server epoch", &epoch.to_string());
    ui.kv(
        "lease / retention",
        &format!("{lease_ms} ms lease  •  {retained_window}-change retained window"),
    );
    let mdns_status = if mdns_handle.is_some() {
        format!(
            "{}  advertising {SERVICE_TYPE}",
            ui.badge("ACTIVE", COLOR_GREEN)
        )
    } else {
        format!(
            "{}  explicit `--endpoint` mode",
            ui.badge("DISABLED", COLOR_YELLOW)
        )
    };
    ui.kv("mDNS discovery", &mdns_status);
    ui.kv("cert sha256", &fp);
    ui.kv("default room", &room.to_string());
    ui.kv(
        "demo tokens",
        "tok-alice (team), tok-bob (team), tok-auditor (public)",
    );

    ui.section("💡", "Connect From Another Terminal");
    ui.kv("list LAN services", "cargo run -p lan_presence -- list");
    ui.kv(
        "watch via mDNS",
        &format!(
            "cargo run -p lan_presence -- watch --service {name} --cert-sha256 {fp} --token tok-bob --room {room}"
        ),
    );
    ui.kv(
        "publish via mDNS",
        &format!(
            "cargo run -p lan_presence -- publish --service {name} --cert-sha256 {fp} --token tok-alice --room {room} --resource laptop --activity editing --focus pairing"
        ),
    );
    ui.kv("shutdown", "press Ctrl+C to unregister and stop");

    tokio::signal::ctrl_c().await?;

    ui.section("🛑", "Shutting Down");
    if let Some((mdns, reg)) = mdns_handle {
        reg.unregister();
        mdns.shutdown();
        ui.kv("mDNS", "unregistered service advertisement");
    }
    server.shutdown().await;
    ui.kv("server", "stopped cleanly");
    Ok(())
}

async fn run_watch(ui: &Ui, args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let flags = parse_cli_flags(
        args,
        &[
            "--service",
            "--endpoint",
            "--timeout-ms",
            "--cert-sha256",
            "--token",
            "--room",
        ],
        &[],
    )?;
    let cert_hex = flags.require("--cert-sha256")?;
    let token = flags.require("--token")?;
    let room = RoomId::new(flags.value("--room").unwrap_or("eng-room"));
    let cert_hash = parse_sha256_hex(cert_hex)?;
    let candidate = resolve_target(&flags).await?;

    let (connected_url, client) = connect_candidate(
        &candidate,
        cert_hash,
        token,
        ClientTransportOptions::default(),
    )
    .await?;

    ui.banner("👀", "LAN Presence Watcher");
    ui.kv("target", &connected_url);
    ui.kv("resolved via", &candidate.source.to_string());
    ui.kv("room", &room.to_string());
    ui.kv(
        "session",
        &format!(
            "{}  {} (sid={}, epoch={})",
            ui.badge("AUTHENTICATED", COLOR_GREEN),
            client.principal(),
            client.session_id(),
            client.server_epoch(),
        ),
    );

    let mut watcher: AsyncWatcher<NetSchema, _> = AsyncWatcher::new(
        client.open_watch_transport().await?,
        WatchScope::Context(room),
        WireLimits::default(),
    );

    ui.section("📡", "Live Presence Stream (Ctrl+C to stop)");
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            step = watcher.step() => {
                match step? {
                    WatchStepOutcome::BaselineApplied { position, snapshot_count } => {
                        ui.kv(
                            "baseline",
                            &format!(
                                "{}  seq=#{} ({snapshot_count} snapshots)",
                                ui.badge("BASELINE", COLOR_GREEN),
                                position.sequence
                            ),
                        );
                        print_replica_snapshots(ui, &watcher);
                    }
                    WatchStepOutcome::DeltaApplied { position, applied_changes } => {
                        ui.kv(
                            "delta",
                            &format!(
                                "{}  seq=#{} (+{applied_changes} change(s))",
                                ui.badge("DELTA", COLOR_CYAN),
                                position.sequence
                            ),
                        );
                        print_replica_snapshots(ui, &watcher);
                    }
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
                        ui.kv(
                            "resync",
                            &format!("{}  {detail}", ui.badge("RESYNC", COLOR_YELLOW)),
                        );
                    }
                    WatchStepOutcome::StreamClosed => {
                        ui.kv("stream", &ui.badge("CLOSED", COLOR_RED));
                        break;
                    }
                    WatchStepOutcome::DuplicateIgnored | WatchStepOutcome::StaleEventIgnored => {}
                }
            }
        }
    }

    client.close();
    Ok(())
}

pub(crate) async fn run_publish(
    ui: &Ui,
    args: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let parsed = parse_publish_args(args)?;
    let candidate = resolve_target(&parsed.flags).await?;

    let (connected_url, client) = connect_candidate(
        &candidate,
        parsed.cert_hash,
        &parsed.token,
        ClientTransportOptions::default(),
    )
    .await?;
    let receipt = client.publish(parsed.request.clone()).await?;

    ui.banner("📤", "LAN Presence Publish");
    ui.kv("target", &connected_url);
    ui.kv("principal", &client.principal().to_string());
    ui.kv(
        "room / resource",
        &format!("{} / {}", parsed.request.room, parsed.request.resource),
    );
    print_receipt(ui, "server receipt", &receipt);

    client.close();

    if let RpcResponse::Error { code, message } = receipt {
        return Err(format!("publish rejected ({code:?}): {message}").into());
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub(crate) struct ParsedPublishArgs {
    pub(crate) flags: ParsedFlags,
    pub(crate) cert_hash: example_webtransport::client::Sha256Digest,
    pub(crate) token: String,
    pub(crate) request: PublishRequest,
}

pub(crate) fn parse_publish_args(
    args: &[String],
) -> Result<ParsedPublishArgs, Box<dyn std::error::Error>> {
    let flags = parse_cli_flags(
        args,
        &[
            "--service",
            "--endpoint",
            "--timeout-ms",
            "--cert-sha256",
            "--token",
            "--room",
            "--resource",
            "--visibility",
            "--activity",
            "--availability",
            "--focus",
            "--status",
        ],
        &[],
    )?;
    let cert_hex = flags.require("--cert-sha256")?;
    let token = flags.require("--token")?.to_owned();
    let room = RoomId::new(flags.value("--room").unwrap_or("eng-room"));
    let resource = ResourceId::new(flags.value("--resource").unwrap_or("cli"));
    let cert_hash = parse_sha256_hex(cert_hex)?;

    let visibility = match flags.value("--visibility").unwrap_or("public") {
        "public" => WireVisibility::Public,
        "team-only" => WireVisibility::Restricted(RoomVisibility::TeamOnly(room.clone())),
        "private" => WireVisibility::Private,
        other => {
            return Err(
                format!("invalid --visibility `{other}` (use public|team-only|private)").into(),
            );
        }
    };
    let activity = match flags.value("--activity") {
        Some(raw) => FacetPatch::Set(parse_activity(raw)?),
        None => FacetPatch::Keep,
    };
    let availability = match flags.value("--availability") {
        Some(raw) => FacetPatch::Set(parse_availability(raw)?),
        None => FacetPatch::Keep,
    };
    let focus = match (flags.value("--focus"), flags.value("--status")) {
        (Some(_), Some(_)) => {
            return Err("cannot pass both `--focus` and `--status` (they are aliases)".into());
        }
        (Some(text), None) | (None, Some(text)) => FacetPatch::Set(text.to_owned()),
        (None, None) => FacetPatch::Keep,
    };

    Ok(ParsedPublishArgs {
        flags,
        cert_hash,
        token,
        request: PublishRequest {
            room,
            resource,
            visibility,
            activity,
            availability,
            focus,
        },
    })
}

async fn resolve_target(
    flags: &ParsedFlags,
) -> Result<CandidateEndpoint, Box<dyn std::error::Error>> {
    if flags.value("--endpoint").is_some() && flags.value("--service").is_some() {
        return Err("specify either `--endpoint` or `--service`, not both".into());
    }
    if let Some(url) = flags.value("--endpoint") {
        return Ok(CandidateEndpoint::from_explicit_url(url)?);
    }
    let service = flags.require("--service")?;
    let timeout_ms: u64 = flags
        .value("--timeout-ms")
        .map(str::parse::<u64>)
        .transpose()?
        .unwrap_or(2_000);

    let mdns = MdnsDiscovery::new()?;
    let candidates = mdns.browse(Duration::from_millis(timeout_ms)).await?;
    mdns.shutdown();
    let chosen = select_candidate(&candidates, service)?.clone();
    if !chosen.is_compatible() {
        return Err(format!(
            "discovered service `{}` advertises incompatible protocol v{} / {}",
            chosen.instance_name, chosen.protocol_version, chosen.transport
        )
        .into());
    }
    Ok(chosen)
}

fn print_replica_snapshots(ui: &Ui, watcher: &AsyncWatcher<NetSchema, WebTransportWatchTransport>) {
    let snapshots = watcher.replica().snapshots();
    if snapshots.is_empty() {
        ui.detail("entries", &ui.dim("(none)"));
        return;
    }
    for snap in snapshots {
        let res = snap
            .address
            .resource
            .as_ref()
            .map_or_else(|| "none".to_owned(), ToString::to_string);
        let focus = snap
            .extension_facets()
            .next()
            .map(|StatusFacet::Focus(text)| format!("  focus=\"{text}\""))
            .unwrap_or_default();
        ui.detail(
            &format!("{} / {res}", snap.address.subject),
            &format!(
                "{}{}",
                ui.headline(snap.availability(), snap.activity()),
                ui.dim(&focus)
            ),
        );
    }
}

fn print_receipt(ui: &Ui, label: &str, resp: &RpcResponse) {
    match resp {
        RpcResponse::Published {
            observed_at,
            expires_at,
            outcome,
            sequence,
        } => {
            let badge = match outcome {
                PublishReceiptOutcome::Recorded => ui.badge("RECORDED", COLOR_GREEN),
                PublishReceiptOutcome::Refreshed => ui.badge("REFRESHED", COLOR_CYAN),
                PublishReceiptOutcome::IgnoredStale => ui.badge("STALE", COLOR_YELLOW),
            };
            let seq = sequence.map_or_else(|| "none".to_owned(), |s| format!("#{s}"));
            let exp = expires_at.map_or_else(|| "unchanged".to_owned(), |t| t.to_string());
            ui.kv(
                label,
                &format!("{badge}  seq={seq}, t={observed_at}, expires={exp}"),
            );
        }
        RpcResponse::Retracted { sequence } => {
            let seq = sequence.map_or_else(|| "none".to_owned(), |s| format!("#{s}"));
            ui.kv(
                label,
                &format!("{}  seq={seq}", ui.badge("RETRACTED", COLOR_MAGENTA)),
            );
        }
        RpcResponse::Error { code, message } => {
            ui.kv(
                label,
                &format!("{}  ({code:?}) {message}", ui.badge("ERROR", COLOR_RED)),
            );
        }
        RpcResponse::Roster { entries, .. } => {
            ui.kv(label, &format!("{} subject(s)", entries.len()));
        }
    }
}

fn parse_activity(raw: &str) -> Result<WireActivity, String> {
    match raw {
        "idle" => Ok(WireActivity::Idle),
        "observing" => Ok(WireActivity::Observing),
        "navigating" => Ok(WireActivity::Navigating),
        "editing" => Ok(WireActivity::Editing),
        "presenting" => Ok(WireActivity::Presenting),
        "acting" => Ok(WireActivity::Acting),
        other => Err(format!("unknown --activity `{other}`")),
    }
}

fn parse_availability(raw: &str) -> Result<WireAvailability, String> {
    match raw {
        "available" => Ok(WireAvailability::Available),
        "busy" => Ok(WireAvailability::Busy),
        "away" => Ok(WireAvailability::Away),
        "offline" => Ok(WireAvailability::Offline),
        other => Err(format!("unknown --availability `{other}`")),
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ParsedFlags {
    values: BTreeMap<String, String>,
    booleans: Vec<String>,
}

impl ParsedFlags {
    fn value(&self, flag: &str) -> Option<&str> {
        self.values.get(flag).map(String::as_str)
    }

    fn require(&self, flag: &str) -> Result<&str, String> {
        self.value(flag)
            .ok_or_else(|| format!("missing required flag `{flag}`"))
    }

    fn has(&self, flag: &str) -> bool {
        self.booleans.iter().any(|item| item == flag)
    }
}

/// Strictly parses CLI flags against allowed value and boolean flag names,
/// rejecting unknown options, unexpected positional arguments, and missing
/// values.
pub(crate) fn parse_cli_flags(
    args: &[String],
    value_flags: &[&str],
    bool_flags: &[&str],
) -> Result<ParsedFlags, String> {
    let mut parsed = ParsedFlags::default();
    let mut idx = 0;
    while idx < args.len() {
        let token = args[idx].as_str();
        if bool_flags.contains(&token) {
            parsed.booleans.push(token.to_owned());
            idx += 1;
            continue;
        }
        if value_flags.contains(&token) {
            let Some(val) = args.get(idx + 1) else {
                return Err(format!("flag `{token}` requires a value"));
            };
            if val.starts_with("--") || val == "-h" {
                return Err(format!(
                    "flag `{token}` requires a value (got flag `{val}`)"
                ));
            }
            parsed.values.insert(token.to_owned(), val.clone());
            idx += 2;
            continue;
        }
        return Err(format!("unrecognized CLI argument `{token}`"));
    }
    Ok(parsed)
}
