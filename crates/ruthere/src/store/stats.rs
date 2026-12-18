// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

/// Point-in-time diagnostic gauges and cumulative lifecycle counters for an
/// [`InMemoryStore`](crate::InMemoryStore).
///
/// Obtained from [`InMemoryStore::stats`](crate::InMemoryStore::stats),
/// [`PresenceServer::stats`](crate::PresenceServer::stats),
/// or `ruthere_wire::watch::WatchHost::stats`. Computing `StoreStats` is `O(1)`
/// and allocation-free: live gauges read current index sizes directly
/// immediately after each mutation, while cumulative counters are maintained
/// incrementally with saturating arithmetic and never roll back on compaction
/// or removal.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct StoreStats {
    /// Number of active `(address, origin)` entries currently stored.
    pub active_entries: usize,
    /// Number of distinct contexts with at least one active entry.
    pub active_contexts: usize,
    /// Number of distinct subjects with at least one active entry.
    pub active_subjects: usize,
    /// Number of active entries carrying a finite expiry deadline.
    pub expiring_entries: usize,
    /// Number of change records currently retained in the in-memory log.
    pub retained_changes: usize,
    /// Oldest cursor sequence still queryable without a resync gap.
    pub retained_floor_sequence: u64,
    /// Most recently assigned store sequence.
    pub last_sequence: u64,
    /// Total logged publishes, including any explicitly sequenced refreshes.
    pub recorded_publishes: u64,
    /// Total updates applied as liveness-only refreshes without logging.
    pub refreshed_publishes: u64,
    /// Total updates ignored because `observed_at` was older than stored state.
    pub ignored_stale_publishes: u64,
    /// Total entries removed via explicit retraction.
    pub retracted_entries: u64,
    /// Total entries removed via expiry.
    pub expired_entries: u64,
    /// Total retained change records removed by compaction.
    pub compacted_changes: u64,
}
