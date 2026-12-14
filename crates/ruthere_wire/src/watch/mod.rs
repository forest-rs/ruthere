// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Runtime-agnostic watch, replication, and resynchronization ergonomics for
//! `ruthere`.
//!
//! `watch` builds directly on [`ruthere`] and [`crate::v1`] to turn local
//! watcher cursors into restart-safe, visibility-preserving remote watch
//! streams without depending on any specific async runtime or network
//! transport.
//!
//! # Components
//!
//! - [`WatchHost`]: server-side wrapper around [`ruthere::PresenceServer`]
//!   that attaches an explicit server `epoch`, [`crate::ClockDomain`],
//!   view-token derivation, and [`crate::WireLimits`] to serve atomic
//!   [`crate::v1::WireBaseline`] captures, bounded
//!   [`crate::v1::WireDeltaBatch`] polls, and
//!   [`crate::v1::WireWatchEvent::ResyncRequired`] responses.
//! - [`BoundedWatchQueue`]: per-subscriber bounded push buffer that collapses
//!   overflow into [`crate::v1::ResyncReason::SlowConsumer`] and drops
//!   unanchored deltas until a replacement baseline on a newer generation is
//!   enqueued.
//! - [`RemoteReplica`]: client-side materialized mirror with deterministic read
//!   ordering, idempotent duplicate and overlapping-retry handling,
//!   [`ruthere::StoreChangeKind::Hidden`] /
//!   [`ruthere::StoreChangeKind::Revealed`] support, and server-authoritative
//!   expiry (preserving heartbeat coalescing).
//! - [`WatchTransport`] & [`AsyncWatcher`]: runtime-agnostic
//!   [`core::future::Future`] driver automating the full
//!   `Subscribe -> Baseline -> Delta -> Disconnect -> Resume -> ResyncRequired -> Baseline`
//!   lifecycle over any transport (WebTransport, `WebSocket`, channels, or WASM).
//!
//! # Authority Contracts
//!
//! - **Server-authoritative expiry:** [`RemoteReplica`] never runs local TTL
//!   eviction against snapshot `expiry` fields. Because `ruthere::InMemoryStore`
//!   coalesces liveness-only heartbeats (`PublishOutcome::Refreshed`) without
//!   advancing the retained sequence, entries stay alive on remote replicas
//!   until the server emits `Expired`, `Retracted`, `Hidden`, or a replacement
//!   `Baseline`.
//! - **Projection authority:** [`RemoteReplica`] mirrors canonical per-(address,
//!   origin) snapshots so clients can run custom snapshot-only policies or
//!   derived operational views locally. Projections that rely on
//!   [`ruthere::DefaultSubjectProjectionPolicy`]'s private sequence tie-breaker
//!   remain authoritative on the server (and can be sent via
//!   [`crate::v1::WireSubjectSummary`] or application roster DTOs).

mod async_watch;
mod host;
mod queue;
mod replica;

#[cfg(test)]
mod tests;

pub use async_watch::{AsyncWatcher, WatchDriverError, WatchStepOutcome, WatchTransport};
pub use host::WatchHost;
pub use queue::{BoundedWatchQueue, QueuePushOutcome};
pub use replica::{ApplyOutcome, RemoteReplica, ReplicaError, ReplicaState, ReplicaStats};
