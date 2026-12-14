# `ruthere`

Scoped, time-sensitive presence storage, subject projections, visibility
filtering, watcher cursors, and process-local serving for Rust
(`#![no_std]` + `alloc`).

`ruthere` is the primary in-process crate. It re-exports all of `ruthere_core`
(schemas, addresses, facets, updates, snapshots, and `PresenceBeacon`)
alongside the `store` and `server` modules so most applications need only one
dependency.

## Quick Start

```toml
[dependencies]
ruthere = "0.1"
```

```rust
use ruthere::{
    Activity, Availability, ExpiryPolicy, InMemoryStore, PresenceAddress, PresenceBeacon,
    PublishOutcome, Schema, Timestamp, Visibility,
};

type DocSchema = Schema<&'static str, &'static str, &'static str, &'static str, &'static str>;

let beacon = PresenceBeacon::<DocSchema>::new(
    PresenceAddress::new("alice", "doc-42", Some("browser-tab")),
    "session/browser",
)
.with_visibility(Visibility::Restricted("doc-members"))
.with_expiry_policy(ExpiryPolicy::After(60));

let mut store = InMemoryStore::<DocSchema>::new();
let outcome = store.publish(
    beacon
        .heartbeat_at(Timestamp::new(100))
        .set_availability(Availability::Available)
        .set_activity(Activity::Editing),
);

assert_eq!(outcome, PublishOutcome::Recorded(1));
let summary = store
    .subject_summary_in_context(&"alice", &"doc-42")
    .expect("alice is present in doc-42");
assert_eq!(summary.activity, Some(Activity::Editing));
```

## Sibling Crates

- **`ruthere_core`**: dependency-free semantic vocabulary and `PresenceBeacon`
  for lightweight publishers.
- **`ruthere_wire`**: portable, versioned (`v1`) Serde DTOs, `WireLimits`
  validation, and runtime-agnostic remote replication (`WatchHost`,
  `BoundedWatchQueue`, `RemoteReplica`, `AsyncWatcher`).

## Details

- **MSRV:** Rust 1.88 (`#![no_std]` + `alloc`).
- **License:** Dual-licensed under `Apache-2.0 OR MIT`.
