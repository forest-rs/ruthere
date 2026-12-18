# R U There?

`ruthere` helps Rust applications answer "who or what is here right now?" in a
way that stays useful once presence stops being a single online/offline bit.

It is for systems where one person, agent, device, shipment, or other subject
can show up in several places at once: a browser tab editing a document, a
phone idling in the same workspace, a coding agent corroborated by an
independent supervisor, or a public observer joining a live view. Publishers
send small typed updates, and `ruthere` maintains canonical per-resource,
per-origin truth alongside derived subject summaries, visibility-filtered
reads, and restart-safe watcher replication.

## Where it fits

A service can use `ruthere` for the live state behind a fleet dashboard
while keeping its own scheduler, credentials and database. In a Rust
process, start with the store. For another language, one option is to
expose just the application view as JSON. For example,
[Birdsong](https://github.com/forest-rs/birdsong) uses the store for coding
agents and exposes `birdsong subscribe --json` to other processes. A Go
consumer can read that stream without implementing the Rust wire types.

The [fleet example](examples/supervised_worker_fleet) separates worker
liveness from task progress. The [network example](examples/networked_presence)
shows where to enforce permissions and how clients recover after disconnects.
Both are runnable examples. You choose the integration for your service.

Non-goals (for the published crates):

- transport, auth, or push delivery
- a mandatory wire codec or async runtime
- durable storage
- a built-in authorization or policy engine

## Crates

| Crate | Purpose | Dependencies |
|---|---|---|
| [`ruthere_core`](crates/ruthere_core) | `#![no_std]` + `alloc` semantic types (`PresenceSchema`, `Schema`, `PresenceAddress`, `Timestamp`, `Expiry`, `Visibility`, facets, `PresenceUpdate`, `PresenceSnapshot`, `PresenceBeacon`) | None |
| [`ruthere`](crates/ruthere) | `#![no_std]` + `alloc` in-process runtime re-exporting `ruthere_core` alongside `store` (`InMemoryStore`, projections, visibility filtering, `WatcherCursor`, `StoreStats`) and `server` (`PresenceServer`, `PresenceIngress`, `PresenceWatch`) | `ruthere_core`, `hashbrown` |
| [`ruthere_wire`](crates/ruthere_wire) | `#![no_std]` + `alloc` portable, versioned (`v1`) Serde DTOs, `WireLimits` validation, and runtime-agnostic remote replication (`WatchHost`, `BoundedWatchQueue`, `RemoteReplica`, `WatchTransport`, `AsyncWatcher`) | `ruthere_core`, `ruthere`, `hashbrown`, `serde` |

Most in-process applications need only `ruthere = "0.1"`. Add `ruthere_wire`
when crossing process or network boundaries, or depend directly on
`ruthere_core` for lightweight publishers.

The runnable examples live as separate unpublished workspace crates under
`examples/`.

## Concepts

- **subject:** the entity whose presence is described (human, agent, vehicle,
  etc.).
- **context:** the scope where that presence is meaningful (room, document,
  repo, fleet).
- **resource:** an optional contributor to a subject's presence in one context,
  such as a browser tab, worktree, tracker, or terminal session.
- **origin:** the publisher or observer that asserted the facts (distinct from
  ownership, enabling independent supervisor observations alongside
  self-reports).
- **facet:** a typed presence fact, either built in (`Availability`,
  `Activity`, `LastSeen`) or application-defined (`ExtensionFacet`).
- **watcher cursor:** a local retained-log sequence position (`WatcherCursor`)
  or cross-process `(epoch, view, sequence)` position (`WatchPosition`) for
  incremental polling and resynchronization.

## Quick Start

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

Run the examples to see the intended call sites across progressively richer
scenarios:

```sh
cargo run -p basic_presence_flow       # Minimal beacon + store + projection
cargo run -p watcher_presence_flow     # Visibility filtering, cursors, compaction, resync
cargo run -p associated_resource_flow  # Multiple resources and independent origins per subject
cargo run -p human_agent_workspace     # Mixed human + coding agent presence and supervision
cargo run -p supervised_worker_fleet   # Multi-task workers, assignment identity, handoffs
cargo run -p networked_presence        # Certificate-pinned WebTransport replication + admission
cargo run -p lan_presence              # Optional mDNS/DNS-SD discovery + CLI (demo/list/serve/watch/publish)
```

## Extension Points

- Bundle application key, visibility, and extension types once via
  `PresenceSchema` (or inline with `Schema<S, C, R, I, V, E>`).
- Add typed extension facets with `ExtensionFacet` (and `impl_wire_extension!`
  or a manual `WireExtension` impl for wire serialization).
- Provide caller-owned `VisibilityPolicy` and `SubjectProjectionPolicy`
  implementations to filtered reads, projections, and watcher polling.
- Implement `ruthere_wire::watch::WatchTransport` over any transport
  (WebTransport, WebSocket, channels, WASM) to drive `AsyncWatcher`.

## Gotchas

- Visibility in `ruthere_core` is only a label; callers supply policy.
- Subject summaries are derived projections. Raw per-resource, per-origin
  snapshots remain the canonical stored truth.
- Expiry is executed explicitly when the caller runs `expire(now)` (scheduled
  via `next_expiry()`), never implicitly on read. Remote replicas rely on
  server-authoritative `Expired` events rather than local TTL timers.
- History grows until you compact it. After processing a batch, call
  `compact_to_latest(n)` to keep a retry window or `discard_changes()` if
  readers only use snapshots. Watchers behind the retained floor must rebuild
  from a fresh baseline.
- `iter_changes_since(sequence)` borrows unfiltered records for trusted local
  processing. Use visibility-aware polling when serving an observer.

## MSRV & License

- **MSRV:** Rust 1.88 (`#![no_std]` + `alloc` for all published crates).
- **License:** Dual-licensed under [`Apache-2.0`](LICENSE-APACHE) OR
  [`MIT`](LICENSE-MIT).
