# `networked_presence`

End-to-end WebTransport (`wtransport 0.7` + Tokio) proving ground for [`ruthere`](../../crates/ruthere) and [`ruthere_wire`](../../crates/ruthere_wire).

## What this example demonstrates

- **Local WebTransport server** bound to `127.0.0.1:0` with a self-signed certificate and client-side SHA-256 certificate pinning.
- **Application-owned authentication and authorization** outside `ruthere`: bearer-token session authentication, per-capability checks (`publish` vs `observe`), room access control, and server-derived subject/origin/timestamp/lease policies.
- **Multiple independent clients and multi-resource subjects**: one subject publishing concurrently from separate resources (`laptop` and `terminal`) with distinct visibility labels and custom extension facets (`StatusFacet::Focus` via `ruthere_wire::impl_wire_extension!`).
- **Incremental replication and snapshot rosters side-by-side**: persistent bidirectional watch streams driven directly by `ruthere_wire::watch::AsyncWatcher` alongside one-shot server-authoritative `ObserveRoster` RPCs.
- **Lifecycle semantics over the wire**: heartbeat coalescing (`PublishOutcome::Refreshed`) with server-authoritative expiry, graceful departure (`Retract`), and silent lease expiry (`Expired`).
- **Recovery and backpressure**: clean disconnect + incremental `Resume`, forced `RetainedGap` recovery after compaction, server restart `EpochMismatch` recovery, dynamic `ScopeOrPolicyChanged` invalidation (both live and while disconnected), per-subscriber `BoundedWatchQueue` `SlowConsumer` recovery, and bounded length-prefixed framing.

## Run

```sh
cargo run -p networked_presence
cargo test -p networked_presence
```
