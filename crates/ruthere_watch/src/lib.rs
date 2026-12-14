// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

#![no_std]

//! Runtime-agnostic watch, replication, and resynchronization ergonomics for
//! `ruthere`.
//!
//! `ruthere_watch` builds directly on [`ruthere_server`] and [`ruthere_wire`]
//! to turn local watcher cursors into restart-safe, visibility-preserving
//! remote watch streams without depending on any specific async runtime or
//! network transport.
//!
//! # Components
//!
//! - [`WatchHost`]: server-side wrapper around [`ruthere_server::PresenceServer`]
//!   that attaches an explicit server `epoch`, [`ruthere_wire::ClockDomain`],
//!   and [`ruthere_wire::WireLimits`] to serve atomic [`ruthere_wire::v1::WireBaseline`]
//!   captures, bounded [`ruthere_wire::v1::WireDeltaBatch`] polls, and
//!   [`ruthere_wire::v1::WireWatchEvent::ResyncRequired`] responses.
//! - [`BoundedWatchQueue`]: per-subscriber bounded push buffer that collapses
//!   overflow into [`ruthere_wire::v1::ResyncReason::SlowConsumer`] and drops
//!   unanchored deltas until a replacement baseline is enqueued.
//! - [`RemoteReplica`]: client-side materialized mirror with deterministic read
//!   ordering, idempotent duplicate and overlapping-retry handling,
//!   [`ruthere_store::StoreChangeKind::Hidden`] /
//!   [`ruthere_store::StoreChangeKind::Revealed`] support, and
//!   server-authoritative expiry (preserving heartbeat coalescing).
//! - [`WatchTransport`] & [`AsyncWatcher`]: runtime-agnostic
//!   [`core::future::Future`] driver automating the full
//!   `Subscribe -> Baseline -> Delta -> Disconnect -> Resume -> ResyncRequired -> Baseline`
//!   lifecycle over any transport (WebTransport, `WebSocket`, channels, or WASM).
//!
//! # Authority Contracts
//!
//! - **Server-authoritative expiry:** [`RemoteReplica`] never runs local TTL
//!   eviction against snapshot `expiry` fields. Because `ruthere_store`
//!   coalesces liveness-only heartbeats (`PublishOutcome::Refreshed`) without
//!   advancing the retained sequence, entries stay alive on remote replicas
//!   until the server emits `Expired`, `Retracted`, `Hidden`, or a replacement
//!   `Baseline`.
//! - **Projection authority:** [`RemoteReplica`] mirrors canonical per-(address,
//!   origin) snapshots so clients can run custom snapshot-only policies or
//!   derived operational views locally. Projections that rely on
//!   [`ruthere_store::DefaultSubjectProjectionPolicy`]'s private sequence
//!   tie-breaker remain authoritative on the server (and can be sent via
//!   [`ruthere_wire::v1::WireSubjectSummary`] or application roster DTOs).

extern crate alloc;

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
