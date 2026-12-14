# ruthere

Scoped, time-sensitive presence storage, projection, visibility filtering,
watcher cursors, and process-local serving for Rust (`#![no_std]` + `alloc`).

`ruthere` re-exports [`ruthere_core`] (schemas, addresses, facets, updates,
snapshots, and `PresenceBeacon`) alongside the `store` and `server` modules so
most in-process applications need only one dependency:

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
assert!(store.subject_summary_in_context(&"alice", &"doc-42").is_some());
```

For lightweight publishers that only construct updates, depend directly on
`ruthere_core`. For versioned wire serialization and remote watch/resync
replication across process boundaries, add `ruthere_wire`.
