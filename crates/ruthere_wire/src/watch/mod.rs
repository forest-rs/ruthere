// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Runtime-agnostic watch, replication, and resynchronization ergonomics for
//! `ruthere`.
//!
//! `watch` builds directly on [`ruthere`] and [`v1`](crate::v1) to turn local
//! watcher cursors into restart-safe, visibility-preserving remote watch
//! streams without depending on any specific async runtime or network
//! transport.
//!
//! # Components
//!
//! - [`WatchHost`]: server-side wrapper around [`ruthere::PresenceServer`]
//!   that attaches an explicit server `epoch`, [`ClockDomain`](crate::ClockDomain),
//!   view-token derivation, and [`WireLimits`](crate::WireLimits) to serve atomic
//!   [`WireBaseline`](crate::v1::WireBaseline) captures, bounded
//!   [`WireDeltaBatch`](crate::v1::WireDeltaBatch) polls, and
//!   [`WireWatchEvent::ResyncRequired`](crate::v1::WireWatchEvent::ResyncRequired) responses.
//! - [`WatchDeliveryCursor`] lets [`WatchHost::poll_changed`] skip empty
//!   deliveries while safely compacting filtered history.
//! - [`BoundedWatchQueue`]: per-subscriber bounded push buffer that collapses
//!   overflow into [`ResyncReason::SlowConsumer`](crate::v1::ResyncReason::SlowConsumer) and drops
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
//! - **Server-authoritative expiry & liveness lag:** [`RemoteReplica`] never
//!   runs local TTL eviction against snapshot `expiry` fields. Because
//!   `ruthere::InMemoryStore` coalesces heartbeats by default
//!   (`PublishOutcome::Refreshed`) without advancing the retained sequence,
//!   entries stay alive on remote replicas until the server emits `Expired`,
//!   `Retracted`, `Hidden`, or a replacement `Baseline`. For the same reason,
//!   liveness-only fields (`observed_at`, `expiry`, and `LastSeen`) on an
//!   incremental replica may lag behind the server or a freshly baselined peer
//!   until a recorded update carrying those fields or a fresh baseline
//!   arrives; semantic state and canonical facet ordering always remain exact.
//! - **Projection authority:** [`RemoteReplica`] mirrors canonical per-(address,
//!   origin) snapshots so clients can run custom snapshot-only policies or
//!   derived operational views locally. Projections that rely on
//!   [`ruthere::DefaultSubjectProjectionPolicy`]'s private sequence tie-breaker
//!   remain authoritative on the server (and can be sent via
//!   [`WireSubjectSummary`](crate::v1::WireSubjectSummary) or application roster DTOs).
//!
//! # Example: Slow-Consumer Queue Recovery
//!
//! ```
//! use ruthere::{
//!     Activity, Expiry, PresenceAddress, PresenceUpdate, Schema, Timestamp, Visibility, WatchScope,
//!     by_visibility_label,
//! };
//! use ruthere_wire::v1::{ResyncReason, WireWatchEvent};
//! use ruthere_wire::watch::{
//!     ApplyOutcome, BoundedWatchQueue, QueuePushOutcome, RemoteReplica, WatchHost,
//! };
//! use ruthere_wire::{ClockDomain, WireLimits};
//!
//! type S = Schema<String, String, String, String, ()>;
//!
//! let limits = WireLimits {
//!     max_changes_per_batch: 1,
//!     ..WireLimits::default()
//! };
//! let mut host = WatchHost::<S>::new(1, ClockDomain::MonotonicMillis).with_limits(limits);
//! let scope = WatchScope::Context(String::from("room-1"));
//! let view = ("bob", 1_u64);
//! let policy = by_visibility_label(|v: &Visibility<()>| matches!(v, Visibility::Public));
//!
//! // Queue holds at most 1 outbound event before overflowing to SlowConsumer.
//! let mut queue = BoundedWatchQueue::<S>::new(1);
//! let mut replica = RemoteReplica::<S>::new();
//!
//! // 1. Initial Subscribe -> Baseline flows through the subscriber queue.
//! let req = replica.begin_request(&scope);
//! let baseline = host.handle_request(&req, &view, &policy).unwrap();
//! assert_eq!(queue.push(baseline), QueuePushOutcome::Enqueued);
//! assert!(matches!(
//!     replica.apply_event(queue.pop().unwrap(), &limits).unwrap(),
//!     ApplyOutcome::BaselineApplied { snapshot_count: 0, .. }
//! ));
//!
//! // 2. Two publications arrive while the consumer is not draining the queue.
//! for (res, ts) in [("laptop", 100_u64), ("phone", 110)] {
//!     host.try_receive(
//!         PresenceUpdate::new(
//!             PresenceAddress::new(
//!                 String::from("alice"),
//!                 String::from("room-1"),
//!                 Some(String::from(res)),
//!             ),
//!             String::from("session/alice"),
//!             Visibility::Public,
//!             Timestamp::new(ts),
//!             Expiry::Never,
//!         )
//!         .set_activity(Activity::Editing),
//!     )
//!     .unwrap();
//! }
//!
//! let mut cursor = replica.position().unwrap();
//! let delta1 = host.poll(replica.generation(), &scope, &view, &policy, cursor).unwrap();
//! if let WireWatchEvent::Delta(ref batch) = delta1 {
//!     cursor = batch.to;
//! }
//! let delta2 = host.poll(replica.generation(), &scope, &view, &policy, cursor).unwrap();
//! assert_eq!(queue.push(delta1), QueuePushOutcome::Enqueued);
//! assert_eq!(queue.push(delta2), QueuePushOutcome::Overflowed);
//!
//! // 3. Consumer pops synthetic SlowConsumer resync and rebuilds on a new generation.
//! assert_eq!(
//!     replica.apply_event(queue.pop().unwrap(), &limits).unwrap(),
//!     ApplyOutcome::ResyncRequired(ResyncReason::SlowConsumer)
//! );
//! let resubscribe = replica.begin_request(&scope);
//! let replacement = host.handle_request(&resubscribe, &view, &policy).unwrap();
//! assert_eq!(queue.push(replacement), QueuePushOutcome::Enqueued);
//! assert!(matches!(
//!     replica.apply_event(queue.pop().unwrap(), &limits).unwrap(),
//!     ApplyOutcome::BaselineApplied { snapshot_count: 2, .. }
//! ));
//! assert_eq!(replica.len(), 2);
//! ```

mod async_watch;
mod host;
mod queue;
mod replica;

#[cfg(test)]
mod tests;

pub use async_watch::{AsyncWatcher, WatchDriverError, WatchStepOutcome, WatchTransport};
pub use host::{WatchDeliveryCursor, WatchHost};
pub use queue::{BoundedWatchQueue, QueuePushOutcome};
pub use replica::{ApplyOutcome, RemoteReplica, ReplicaError, ReplicaState, ReplicaStats};
