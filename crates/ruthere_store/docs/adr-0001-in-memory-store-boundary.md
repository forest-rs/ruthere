# ADR-0001: `ruthere_store` In-Memory Store Boundary

- Status: Accepted
- Date: 2026-03-23
- Ticket: `rs-gsi2`

## Context

`ruthere_core` now defines the semantic vocabulary for presence facts, but it
deliberately leaves runtime behavior unresolved. The first runtime crate needs
to establish ownership for sequencing, indexing, snapshot reduction, and expiry
without prematurely committing to subscriptions or transport semantics.

## Decision

`ruthere_store` owns the first in-memory runtime for `ruthere`.

The crate:

- stores presence state per `(address, origin)` entry
- assigns a monotonic store sequence to each published update
- reduces published changes into current snapshots
- supports direct lookup by entry key
- supports bulk materialization by address and by context
- prunes expired entries when asked

The crate intentionally does not yet own:

- watcher registration or fanout
- visibility evaluation against observers
- transport-neutral wire models
- replication or merge semantics across stores
- cross-resource aggregation into a single subject-level view

## Reduction Rules

1. A store entry is keyed by `(subject, context, resource, origin)`. While an
   entry remains live, its first-inserted `(address, origin)` key is canonical
   for stored snapshots, retained change events, visibility evaluation, and
   removal events. Likewise, whenever an incoming `visibility` compares equal
   to the stored `visibility` via `PartialEq`, the stored canonical visibility
   value is preserved across snapshots, retained publishes, and removals so
   auxiliary fields ignored by `PartialEq` cannot silently drift.
2. Staleness uses a single entry-level `observed_at` watermark (updated by both
   recorded publishes and liveness refreshes), not per-facet timestamps. An
   update whose `observed_at` is strictly older than the stored `observed_at`
   is ignored (`PublishOutcome::IgnoredStale`), including a delayed clear or
   facet edit older than a newer heartbeat from the same `(address, origin)`.
   Equal `observed_at` timestamps apply in publish order.
3. Non-stale updates replace store metadata (`visibility`, `observed_at`,
   `expiry`) and apply the effective final operation for each facet kind in
   deterministic insertion order.
4. Exact equality (`PartialEq` on visibility labels and `ExtensionFacet`)
   distinguishes semantic transitions from liveness-only refreshes:
   - New entries and updates whose effective final state changes `visibility`,
     adds/changes any non-`LastSeen` facet, or clears any existing facet
     advance the store sequence and append a retained change
     (`PublishOutcome::Recorded(seq)`).
   - Updates to an existing entry whose effective final state only refreshes
     `observed_at`, `expiry`, and/or `LastSeen` update liveness metadata in
     place without churning non-`LastSeen` facets, advancing the sequence, or
     appending to the retained change log (`PublishOutcome::Refreshed`).
5. Entries can be removed either automatically via `expire` (when a finite
   expiry deadline elapses) or explicitly before expiry via `retract`. Both
   remove whole entries, record a retained change carrying the entry's last
   visibility label (`StoreChangeKind::Expired` vs.
   `StoreChangeKind::Retracted`), and free all per-entry state immediately
   without retaining tombstones. A delayed publish arriving after removal is
   therefore treated as a fresh entry. Partial facet expiry and bounded
   tombstone fencing remain out of scope for the local in-memory store.

## Consequences

This gives `ruthere` a real runtime seam without forcing early answers about
subscriptions or distributed ordering. Higher-level crates can now build
delivery and policy on top of a concrete, tested store.
