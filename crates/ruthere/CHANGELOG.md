<!-- Instructions

This changelog follows the patterns described here: <https://keepachangelog.com/en/>.

Subheadings to categorize changes are `added, changed, deprecated, removed, fixed, security`.

-->

# Changelog

The latest release notes for `ruthere` are for [0.1.1](#011-2026-12-18).

## [Unreleased]

## [0.1.1][] (2026-12-18)

This release has an [MSRV][] of 1.88.

### Added

- Opt into `RefreshPolicy::Record` on the store or server to publish lease
  refreshes to watchers without changing semantic ranking. The default
  remains `Coalesce`. Read the active policy with `refresh_policy()`.
  ([#22][] by [@waywardmonkeys][])
- Add `EntryView` and zero-allocation borrowed iterators (`entry`,
  `entry_visible`, `entries_in_scope`, `entries_in_scope_visible`,
  `entries_for_origin`, `entries_for_origin_visible` and `entries_for_address`)
  on `InMemoryStore`. ([#21][] by [@waywardmonkeys][])
- Index stored entries by origin, adding `len_for_origin`,
  `snapshots_for_origin`, `snapshots_for_origin_visible` and `retract_origin`
  on `InMemoryStore` (with `len_for_origin` and `retract_origin` forwarded on
  `PresenceServer`). ([#21][] by [@waywardmonkeys][])
- Add bulk retraction (`retract_scope` and panic-safe `retract_where`),
  zero-clone `contains_key` and `len_in_scope`, and scoped subject summaries
  (`subject_summaries_in_scope*`) on `InMemoryStore` (with `contains_key`,
  `len_in_scope`, `retract_scope` and `retract_where` forwarded on
  `PresenceServer`). ([#21][] by [@waywardmonkeys][])
- Add `address`, `origin`, `entry_key` and `is_removal` accessors on
  `StoreChange` and `StoreChangeKind`. Derive a `PresenceEntryKey` from a
  borrowed beacon, snapshot, or update. ([#21][] by [@waywardmonkeys][])
- Inspect unfiltered history without cloning using `InMemoryStore::iter_changes_since`.
  ([#21][] by [@waywardmonkeys][])
- Trim a batch's history explicitly with `compact_to_latest` or `discard_changes`
  on `InMemoryStore` and `PresenceServer`. Existing retention defaults are unchanged.
  ([#21][] by [@waywardmonkeys][])

## [0.1.0][] (2026-12-15)

This release has an [MSRV][] of 1.88.

This is the initial release.

### Added

- Publish updates to `InMemoryStore` and query snapshots by subject, context
  or address. The store tracks each origin separately, coalesces heartbeats
  and ignores stale updates to live entries.
- Filter snapshots with a visibility policy and combine visible resources into
  a subject summary. Choose how the store ranks competing observations.
- Retract entries explicitly or schedule expiry with `next_expiry` and
  `expire`. Inspect live counts and lifecycle counters with `StoreStats`.
- Follow scoped changes with `WatcherCursor`. Rebuild from current snapshots
  when the retained history no longer covers the cursor.
- Use `PresenceServer` for in-process publishing and watching. The crate
  re-exports `ruthere_core` and supports `no_std` with allocation.

[Unreleased]: https://github.com/forest-rs/ruthere/compare/v0.1.1...HEAD
[0.1.1]: https://github.com/forest-rs/ruthere/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/forest-rs/ruthere/releases/tag/v0.1.0

[MSRV]: https://github.com/forest-rs/ruthere#msrv--license

[#21]: https://github.com/forest-rs/ruthere/pull/21
[#22]: https://github.com/forest-rs/ruthere/pull/22

[@waywardmonkeys]: https://github.com/waywardmonkeys
