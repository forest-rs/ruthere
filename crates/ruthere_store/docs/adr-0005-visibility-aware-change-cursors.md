# ADR-0005: Visibility-Aware Change Cursors

- Status: Accepted
- Date: 2026-03-23
- Ticket: `rs-e347`

## Context

`ruthere_store` supports visibility-aware snapshot and projection reads, but
incremental consumers still only have unfiltered change cursors. That leaves
the watcher story structurally incomplete: a caller can ask what changed since
sequence `N`, but not "what visible changes happened since sequence `N`?"

Expiry removals are the key complication. Once an entry is removed from the
store, the cursor layer still needs enough retained metadata to evaluate
visibility safely.

## Decision

`ruthere_store` now supports visibility-aware retained change cursors.

The store:

- retains visibility labels on expiry-driven and retraction-driven removals
- retains the prior visibility label and post-update materialized snapshot when
  a published update changes an entry's visibility, translating transitions per
  observer on visibility-filtered queries:
  - visible to non-visible synthesizes a redacted
    `StoreChangeKind::Hidden(StoreHidden)` so incremental watchers drop the
    entry without learning its new visibility label or facets
  - non-visible to visible synthesizes `StoreChangeKind::Revealed` carrying the
    complete materialized `PresenceSnapshot` at that sequence so watchers can
    reconstruct facets asserted before or while the entry was hidden even when
    the widening update carries no facet changes
- exposes `changes_since_visible`
- exposes `visible_change_status_since` (treating pending `Hidden` and
  `Revealed` transitions as `RetainedStatus::Pending` to stay consistent with
  `changes_since_visible`)

The crate still does not own the visibility policy itself. Callers supply that
policy through the same `VisibilityPolicy` seam used by snapshot and projection
reads.

## Consequences

The watcher story is now complete within one process-local store:
publish facts, consume visible deltas, materialize visible state, and project
visible subject summaries.
