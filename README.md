# R U There?

`ruthere` helps Rust applications answer "who or what is here right now?" in a
way that stays useful once presence stops being a single online/offline bit.

It is for systems where one person, bot, device, shipment, or other subject can
show up in several places at once: a browser tab editing a document, a phone
idling in the same workspace, a tracker reporting nearby luggage, or a public
observer joining a live view. Publishers send small typed updates, and `ruthere`
keeps the current resource-level state plus the subject-level summaries and
watcher cursors that applications usually need.

Non-goals (for the foundational crates):

- transport, auth, or push delivery
- a mandatory wire format or protocol stack
- durable storage
- a policy engine for visibility decisions

## Crates

- `ruthere_core`: dependency-free `#![no_std]` + `alloc` semantic types for
  schemas, addresses, timestamps, expiry, visibility labels, facets, updates,
  snapshots, and write-side `beacon` helpers (`PresenceBeacon`, `ExpiryPolicy`).
- `ruthere`: `#![no_std]` + `alloc` in-process presence runtime re-exporting
  `ruthere_core` alongside `store` (in-memory reduction, retained changes,
  expiry execution, visibility-filtered reads, subject projections, and watcher
  cursors) and `server` (`PresenceServer`, `PresenceIngress`, `PresenceWatch`).
- `ruthere_wire`: `#![no_std]` + `alloc` portable, versioned (`v1`),
  format-agnostic wire DTOs (`serde`), untrusted-input validation
  (`WireLimits`), and runtime-agnostic remote watch/resync replication
  (`watch`: `WatchHost`, `BoundedWatchQueue`, `RemoteReplica`, `AsyncWatcher`).

The runnable examples live as separate workspace crates under `examples/`.

## Concepts

- subject: the entity whose presence is described.
- context: the scope where that presence is meaningful.
- resource: an optional contributor to a subject's presence in one context,
  such as a device, tracker, shipment, or shared system.
- origin: the publisher or observer that asserted the facts.
- facet: a typed presence fact, either built in or application-defined.
- watcher cursor: a local retained-log sequence position for incremental
  polling.

## Example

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

let summary = store.subject_summary_in_context(&"alice", &"doc-42");

assert_eq!(outcome, PublishOutcome::Recorded(1));
assert!(summary.is_some());
```

## Examples

Run the examples to see the intended call sites:

```sh
cargo run -p basic_presence_flow
cargo run -p watcher_presence_flow
cargo run -p associated_resource_flow
cargo run -p human_agent_workspace
cargo run -p supervised_worker_fleet
cargo run -p networked_presence
cargo run -p lan_presence
```

## Extension Points

- Bundle application key, visibility, and extension types once via
  `PresenceSchema` (or inline with `Schema<S, C, R, I, V, E>`).
- Add typed extension facets with `ExtensionFacet` when built-in availability,
  activity, and last-seen facts are not enough.
- Provide caller-owned visibility policies to filtered store reads and watcher
  polling.
- Build transport, durable storage, subscription identity, or protocol mapping
  in outer crates.

## Gotchas

- Visibility in `ruthere_core` is only a label; callers supply policy.
- Subject summaries are derived projections. Raw per-resource, per-origin
  snapshots remain the canonical stored truth.
- Retained-log compaction can create gaps. A stale watcher must rebuild from
  current materialized state before continuing incremental polling.
- Core crates are intended to stay `no_std` where practical; examples are
  std-only binaries.
