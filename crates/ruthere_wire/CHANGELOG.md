<!-- Instructions

This changelog follows the patterns described here: <https://keepachangelog.com/en/>.

Subheadings to categorize changes are `added, changed, deprecated, removed, fixed, security`.

-->

# Changelog

The latest release notes for `ruthere_wire` are for [0.1.1](#011-2026-12-18).

## [Unreleased]

## [0.1.1][] (2026-12-18)

This release has an [MSRV][] of 1.88.

### Added

- Push subscribers can opt into `WatchHost::poll_changed` with a
  `WatchDeliveryCursor` initialized from the baseline generation and position.
  This skips empty batches across compaction. Existing `poll` callers and v1
  clients need no changes. Use `WatchDeliveryCursor::generation()` for
  session invalidation. ([#22][] by [@waywardmonkeys][])
- Use `WatchHost::with_refresh_policy` to replicate heartbeat timing as
  ordinary v1 published updates and inspect the policy with `refresh_policy()`.
  The server remains responsible for expiry. ([#22][] by [@waywardmonkeys][])
- Add `RemoteReplica::apply_event_with_changes` and
  `AsyncWatcher::step_with_changes` to return the exact canonical `StoreChange`
  records applied from each delta batch without adding cloning overhead to
  `apply_event` or `step`. ([#21][] by [@waywardmonkeys][])
- Add `RemoteReplica::contains_key` and forward `retract_scope`,
  `retract_origin` and `retract_where` on `WatchHost`.
  ([#21][] by [@waywardmonkeys][])
- Forward `compact_to_latest` and `discard_changes` on `WatchHost` for explicit
  history management after delivery. ([#21][] by [@waywardmonkeys][])

### Changed

- Build watch baselines directly from visible entries. The wire format is
  unchanged. On oversized baselines, `LimitExceeded.actual` now counts visible
  entries through the first excess entry. Callers needing the full count can
  use `entries_in_scope_visible(...).count()`. ([#21][] by [@waywardmonkeys][])
- Inspect existing entries via borrowed `EntryView` inside
  `WatchHost::try_receive` instead of cloning full snapshots during admission
  checks. ([#21][] by [@waywardmonkeys][])

## [0.1.0][] (2026-12-15)

This release has an [MSRV][] of 1.88.

This is the initial release.

### Added

- Encode updates, snapshots, subject summaries and watch messages with the
  versioned `v1` Serde types. Choose the codec and transport in your application.
- Validate collection sizes with `WireLimits`. Use `WatchHost::try_receive`
  to check that updates keep snapshots and baselines within those limits.
- Subscribe to a visible baseline and apply incremental changes to a
  `RemoteReplica`. The server decides when entries expire.
- Resume a watch after reconnecting or request a fresh baseline after a
  server restart, a change in scope or visibility, or a gap in delivery.
- Bound pending events with `BoundedWatchQueue` and drive `AsyncWatcher`
  over a custom `WatchTransport`. The crate supports `no_std` with allocation
  and leaves the async runtime to the application.

[Unreleased]: https://github.com/forest-rs/ruthere/compare/v0.1.1...HEAD
[0.1.1]: https://github.com/forest-rs/ruthere/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/forest-rs/ruthere/releases/tag/v0.1.0

[MSRV]: https://github.com/forest-rs/ruthere#msrv--license

[#21]: https://github.com/forest-rs/ruthere/pull/21
[#22]: https://github.com/forest-rs/ruthere/pull/22

[@waywardmonkeys]: https://github.com/waywardmonkeys
