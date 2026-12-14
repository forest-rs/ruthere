# ADR-0002: Subject-Level Projection Boundary

- Status: Accepted
- Date: 2026-03-23
- Ticket: `rs-ogxz`

## Context

`ruthere_store` already materializes current per-resource snapshots, but callers
often need a subject-level view for rendering presence. A user with multiple
active resources should not require every caller to manually aggregate
contradictory or overlapping resource facts in UI code.

At the same time, raw resource snapshots are still valuable and should remain
available. The next slice needs to add subject-level projection without hiding
or rewriting the underlying facts.

## Decision

`ruthere_store` owns subject-level projection as a separate layer above raw
stored entries.

The crate now provides:

- a projected subject summary type
- a default dominance policy for choosing the primary resource-level signal
- store methods that return subject summaries in a context
- summary outputs that preserve the underlying resource snapshots

The projection layer intentionally does not yet own:

- visibility evaluation against observers
- UI formatting or display strings
- subscription fanout
- distributed merge or reconciliation across stores

## Projection Rules

1. Raw snapshots remain the source material and are still directly accessible.
2. Subject summaries group snapshots by `(subject, context)` in deterministic
   first-encounter order.
3. `SubjectProjectionPolicy` compares full `PresenceSnapshot` values via
   `compare_dominance` (with optional `compare_availability` and
   `compare_activity` overrides) so custom policies can weigh extension facets,
   asserting origin authority, and resource identity alongside built-in facets.
   When a policy returns `Ordering::Equal`, the store breaks ties
   deterministically by each entry's last recorded semantic sequence. Because
   store-local sequencing is intentionally kept out of `ruthere_core`'s
   `PresenceSnapshot`, the store is authoritative for projected summaries under
   policies that rely on that tie-breaker; consumers requiring independent
   reconstruction from plain snapshots alone should provide a custom policy
   with a total order over `PresenceSnapshot` fields.
4. `DefaultSubjectProjectionPolicy` picks a dominant resource signal by
   activity rank, then availability rank, deferring ties to the store's
   recorded-sequence tie-breaker rather than liveness timestamps. Consequently,
   default headline fields (`dominant_resource`, `dominant_origin`,
   `availability`, `activity`) remain invariant across coalesced
   `PublishOutcome::Refreshed` heartbeats while `observed_at` and `last_seen`
   report the latest liveness timestamps. `activity_rank` and
   `availability_rank` are exposed as composable helpers for custom policies.
5. The summary headline fields are taken from the dominant resource when
   present, with per-field fallback restricted to snapshots that actually
   assert the missing availability or activity facet.
6. Resource detail is preserved as a vector of underlying snapshots.

## Consequences

This gives callers a calm subject-level API without forcing UI code to invent
its own aggregation semantics. The store remains responsible for projection, and
later slices can add visibility-aware filtering or incremental projections on
top of the same seam.
