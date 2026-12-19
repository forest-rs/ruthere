<!-- Instructions

This changelog follows the patterns described here: <https://keepachangelog.com/en/>.

Subheadings to categorize changes are `added, changed, deprecated, removed, fixed, security`.

-->

# Changelog

The latest release notes for `ruthere_core` are for [0.1.1](#011-2026-12-18).

## [Unreleased]

## [0.1.1][] (2026-12-18)

This release has an [MSRV][] of 1.88.

### Added

- Add `PresenceSnapshot::extension_facet` to look up a custom extension facet
  by kind alongside `availability`, `activity` and `last_seen`.
  ([#21][] by [@waywardmonkeys][])
- Add `const fn PresenceSnapshot::is_expired_by` and make
  `Expiry::is_expired_by` a `const fn`. ([#21][] by [@waywardmonkeys][])

## [0.1.0][] (2026-12-15)

This release has an [MSRV][] of 1.88.

This is the initial release.

### Added

- Describe a subject in a context, with an optional resource and a distinct
  origin for each publisher. Define application types with `PresenceSchema`
  or use the inline `Schema` adapter.
- Set or clear availability, activity, last-seen timestamps and custom facets
  in a `PresenceUpdate`. Read materialized facts from a `PresenceSnapshot`.
- Use `PresenceBeacon` to build updates and heartbeats with a consistent
  address, origin, visibility and expiry policy.
- Build lightweight publishers with `no_std`, allocation and no dependencies.

[Unreleased]: https://github.com/forest-rs/ruthere/compare/v0.1.1...HEAD
[0.1.1]: https://github.com/forest-rs/ruthere/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/forest-rs/ruthere/releases/tag/v0.1.0

[MSRV]: https://github.com/forest-rs/ruthere#msrv--license

[#21]: https://github.com/forest-rs/ruthere/pull/21

[@waywardmonkeys]: https://github.com/waywardmonkeys
