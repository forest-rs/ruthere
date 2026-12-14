# `ruthere_core`

Dependency-free `#![no_std]` + `alloc` semantic core types for scoped,
time-sensitive presence facts.

`ruthere_core` defines the shared vocabulary for `ruthere`: schemas
(`PresenceSchema`, `Schema`), addresses (`PresenceAddress`), timestamps
(`Timestamp`), expiry (`Expiry`, `ExpiryPolicy`), visibility labels
(`Visibility`), built-in and custom facets (`Availability`, `Activity`,
`ExtensionFacet`, `Never`), updates (`PresenceUpdate`), snapshots
(`PresenceSnapshot`), and write-side `beacon` helpers (`PresenceBeacon`).

## When to Use `ruthere_core`

- Depend directly on **`ruthere_core`** for lightweight publishers or shared
  domain-model crates that construct `PresenceUpdate` values without needing an
  in-memory store.
- Depend on **`ruthere`** for most in-process applications (it re-exports all
  of `ruthere_core` alongside `InMemoryStore`, projections, visibility
  filtering, watcher cursors, and `PresenceServer`).
- Add **`ruthere_wire`** for versioned (`v1`) Serde DTOs and cross-process
  watch/resync replication.

## Example

```toml
[dependencies]
ruthere_core = "0.1"
```

```rust
use ruthere_core::{
    Activity, Availability, ExpiryPolicy, PresenceAddress, PresenceBeacon, Schema, Timestamp,
    Visibility,
};

type DocSchema = Schema<&'static str, &'static str, &'static str, &'static str, &'static str>;

let beacon = PresenceBeacon::<DocSchema>::new(
    PresenceAddress::new("alice", "doc-42", Some("browser-tab")),
    "session/browser",
)
.with_visibility(Visibility::Restricted("doc-members"))
.with_expiry_policy(ExpiryPolicy::After(60));

let update = beacon
    .heartbeat_at(Timestamp::new(100))
    .set_availability(Availability::Available)
    .set_activity(Activity::Editing);

assert_eq!(update.observed_at, Timestamp::new(100));
```

## Key Design Notes

- `PresenceAddress` scopes truth by `subject`, `context`, and optional
  `resource`, while `origin` remains a distinct publisher axis on updates and
  snapshots. One subject may have multiple resources and multiple concurrent
  observers without collapsing into a single status bit.
- `resource` is intentionally broader than "one of my devices"—it may be a
  device, browser tab, worktree, tracker, shipment, or another contributor.
- `origin` is provenance for the asserted facts, not an ownership claim.
- **MSRV:** Rust 1.88 (`#![no_std]` + `alloc`, zero dependencies).
- **License:** Dual-licensed under `Apache-2.0 OR MIT`.
