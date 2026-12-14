# ruthere_watch

Runtime-agnostic watch, replication, and resynchronization ergonomics for
`ruthere`.

`ruthere_watch` bridges `ruthere_server` and `ruthere_wire` with four small,
composable pieces that all work in `#![no_std]` + `alloc` (and on WASM) without
depending on Tokio or any other async runtime:

- `WatchHost`: wraps `PresenceServer` with an explicit server `epoch`,
  `ClockDomain`, and `WireLimits` to produce atomic `WireBaseline` snapshots,
  bounded `WireDeltaBatch` updates, and `ResyncRequired` notifications.
- `BoundedWatchQueue`: per-subscriber bounded push queue that prevents slow
  consumers from causing unbounded memory growth by collapsing overflow into
  `ResyncReason::SlowConsumer` until a fresh baseline is delivered.
- `RemoteReplica`: client-side materialized mirror with deterministic read
  order, idempotent duplicate/overlap retry handling, visibility-loss/gain
  (`Hidden` / `Revealed`) transitions, epoch-mismatch detection, and
  server-authoritative expiry (never locally evicting heartbeating entries).
- `WatchTransport` + `AsyncWatcher`: runtime-agnostic `core::future::Future`
  driver that automates `Subscribe -> Baseline -> Delta -> Disconnect -> Resume
  -> ResyncRequired -> Baseline` over any transport.
