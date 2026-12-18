# `ruthere_wire`

Portable, versioned wire representations, serialization, and runtime-agnostic
remote watch/resync replication for `ruthere` (`#![no_std]` + `alloc`).

`ruthere_wire` sits at the process boundary outside `ruthere_core` and
`ruthere` so the core and in-process runtime crates stay free of serialization,
protocol versioning, and remote replication concerns.

## Modules

- **`v1`**: versioned (`PROTOCOL_VERSION_V1`, `WireEnvelope`, `ClockDomain`),
  format-agnostic (`serde`, `default-features = false`) DTOs for addresses,
  updates, materialized snapshots, server-projected summaries, incremental
  changes, and restart-/policy-safe watch cursors
  (`WatchPosition { epoch, view, sequence }`), with `WireLimits` validation and
  out-of-the-box `ruthere::Never` extension support via `WireExtension` and
  `impl_wire_extension!`.
- **`watch`**: runtime-agnostic (`core::future::Future`, zero async runtime
  dependencies) server/client replication primitives — `WatchHost`,
  `BoundedWatchQueue`, `RemoteReplica`, `WatchTransport`, and `AsyncWatcher` —
  supporting native and WASM consumers with server-authoritative expiry
  (preserving heartbeat coalescing by default).

For a dashboard showing time since the latest report, opt into
`WatchHost::with_refresh_policy(ruthere::RefreshPolicy::Record)`. Each
heartbeat advances the sequence and uses one retained change. Replicas
receive updated timestamps through the same v1 delta stream. A notification
consumer should compare the facts it displays before raising another alert.

## Example

```toml
[dependencies]
ruthere = "0.1"
ruthere_wire = "0.1"
```

```rust
use ruthere::{
    Activity, Expiry, PresenceAddress, PresenceUpdate, Schema, Timestamp, Visibility, WatchScope,
    by_visibility_label,
};
use ruthere_wire::watch::{ApplyOutcome, RemoteReplica, WatchHost};
use ruthere_wire::{ClockDomain, WireEnvelope, WireLimits};

// Use owned axis types (such as String or integer IDs) so WireEnvelope values
// implement DeserializeOwned and work directly with JSON, postcard, CBOR, etc.
type RoomSchema = Schema<String, String, String, String, ()>;

let limits = WireLimits::default();
let mut host = WatchHost::<RoomSchema>::new(1, ClockDomain::MonotonicMillis).with_limits(limits);
let scope = WatchScope::Context(String::from("room-1"));
let view = ("bob", 1_u64);
let policy = by_visibility_label(|vis: &Visibility<()>| matches!(vis, Visibility::Public));

let mut replica = RemoteReplica::<RoomSchema>::new();
let subscribe = WireEnvelope::v1(replica.begin_request(&scope));
let baseline = host
    .handle_request(&subscribe.into_v1().unwrap(), &view, &policy)
    .unwrap();
assert!(matches!(
    replica.apply_event(baseline, &limits).unwrap(),
    ApplyOutcome::BaselineApplied { snapshot_count: 0, .. }
));

host.try_receive(
    PresenceUpdate::new(
        PresenceAddress::new(
            String::from("alice"),
            String::from("room-1"),
            Some(String::from("laptop")),
        ),
        String::from("session/alice"),
        Visibility::Public,
        Timestamp::new(100),
        Expiry::At(Timestamp::new(60_100)),
    )
    .set_activity(Activity::Editing),
)
.unwrap();
let delta = host
    .poll(replica.generation(), &scope, &view, &policy, replica.position().unwrap())
    .unwrap();
assert!(matches!(
    replica.apply_event(delta, &limits).unwrap(),
    ApplyOutcome::DeltaApplied { applied_changes: 1, .. }
));
assert_eq!(replica.len(), 1);
```

## Details

- **MSRV:** Rust 1.88 (`#![no_std]` + `alloc`, no codec or async runtime lock-in).
- **License:** Dual-licensed under `Apache-2.0 OR MIT`.
