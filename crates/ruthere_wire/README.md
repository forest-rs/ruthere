# ruthere_wire

Portable, versioned wire representations, serialization, and runtime-agnostic
remote watch/resync replication for `ruthere` (`#![no_std]` + `alloc`).

`ruthere_wire` sits at the process boundary outside `ruthere_core` and
`ruthere` so the core and in-process runtime crates stay free of serialization,
protocol versioning, and remote replication concerns.

## Modules

- `v1`: versioned (`PROTOCOL_VERSION_V1`, `WireEnvelope`, `ClockDomain`),
  format-agnostic (`serde`, `default-features = false`) DTOs for addresses,
  updates, materialized snapshots, server-projected summaries, incremental
  changes, and restart-/policy-safe watch cursors (`WatchPosition { epoch,
  view, sequence }`), with `WireLimits` validation and out-of-the-box
  `ruthere_core::Never` extension support via `WireExtension`.
- `watch`: runtime-agnostic (`core::future::Future`, zero async runtime deps)
  server/client replication primitives — `WatchHost`, `BoundedWatchQueue`,
  `RemoteReplica`, `WatchTransport`, and `AsyncWatcher` — supporting native and
  WASM consumers with server-authoritative expiry (preserving heartbeat
  coalescing).
