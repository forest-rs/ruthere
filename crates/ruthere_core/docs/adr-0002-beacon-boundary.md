# ADR-0002: `ruthere_core::beacon` Boundary

- Status: Accepted (folded from `ruthere_beacon` into `ruthere_core::beacon` pre-0.1.0)
- Date: 2026-03-27 (consolidated 2026-12-14)
- Ticket: `rb-xgra`

## Context

`ruthere_core` defines calm update types, and `ruthere` provides watcher
cursors on the read side. The write side is still repetitive without a helper:
callers repeatedly restate address, origin, visibility, and expiry details
every time they publish an update.

Because `beacon` introduces zero external dependencies and is almost always
consumed alongside `ruthere_core`, folding it into `ruthere_core::beacon`
preserves the semantic module boundary while keeping lightweight publishers on
a single dependency-free crate.

## Decision

`ruthere_core::beacon` owns publication ergonomics for one addressed presence
source.

The module:

- stores one `(address, origin)` publication target
- stores stable visibility and expiry policy
- resolves expiry for each observation timestamp
- builds ready-to-publish `PresenceUpdate` values
- provides a small common-path helper for heartbeat updates

The module intentionally does not own:

- storage or materialization
- transport or server behavior
- wall-clock access or background timers
- automatic publishing or retry behavior

## Consequences

This gives `ruthere_core` a calm write-side seam alongside the semantic types
without adding dependencies or inventing a runtime.
