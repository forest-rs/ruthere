// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use alloc::collections::VecDeque;
use core::fmt::{self, Debug};

use ruthere_core::PresenceSchema;

use crate::v1::{ResyncReason, WatchPosition, WireWatchEvent};

/// Result of pushing one [`WireWatchEvent`] into a [`BoundedWatchQueue`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum QueuePushOutcome {
    /// The event was queued within capacity.
    Enqueued,
    /// The event was dropped because the queue exceeded capacity or because the
    /// active generation was already invalidated awaiting a replacement
    /// baseline on a strictly newer generation.
    ///
    /// When triggered by capacity overflow, the consumer observes
    /// [`ResyncReason::SlowConsumer`]; when suppressing deltas after an
    /// explicit [`WireWatchEvent::ResyncRequired`], the original resync reason
    /// is preserved.
    Overflowed,
    /// A delayed event from a superseded subscription generation, a duplicate
    /// or older same-generation baseline, or a stale `ResyncRequired` was
    /// ignored without disturbing newer queued state.
    StaleIgnored,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum QueueState {
    /// No events have been accepted yet (or the queue was cleared).
    Empty,
    /// Active generation is streaming events normally within capacity.
    Active,
    /// Active generation overflowed capacity; the next [`BoundedWatchQueue::pop`]
    /// emits a synthetic `ResyncRequired(SlowConsumer)` and transitions to
    /// [`Self::Invalidated`].
    OverflowPending,
    /// Active generation was invalidated by an explicit `ResyncRequired` or
    /// slow-consumer overflow. Only a strictly newer subscription generation
    /// (`generation > latest_generation`) can resume delivery.
    Invalidated,
}

/// Per-subscriber bounded outbound event queue with explicit slow-consumer
/// recovery and generation/order protection.
///
/// # Ordering and Generation Contracts
///
/// - **Initial delivery order:** For a `Subscribe` generation, the server or
///   transport layer must enqueue the initial [`WireWatchEvent::Baseline`]
///   before forwarding any [`WireWatchEvent::Delta`] for that generation (for
///   example, by capturing the baseline and registering the subscriber within
///   the same store-owner turn). A `Resume` generation begins directly with a
///   [`WireWatchEvent::Delta`] (or [`WireWatchEvent::ResyncRequired`]).
/// - **Stale generation rejection:** Events carrying a subscription generation
///   strictly older than the latest accepted generation are rejected with
///   [`QueuePushOutcome::StaleIgnored`] without mutating queued state.
/// - **No same-generation baseline override:** Once a generation is active or
///   invalidated, a delayed or duplicate baseline from that same generation is
///   always ignored (`StaleIgnored`) so it can neither discard newer queued
///   deltas nor cancel a pending [`WireWatchEvent::ResyncRequired`].
/// - **Slow-consumer overflow & recovery:** When buffered deltas exceed
///   `capacity`, `BoundedWatchQueue` drops buffered deltas, emits a single
///   [`WireWatchEvent::ResyncRequired`] carrying [`ResyncReason::SlowConsumer`]
///   at the latest observed `generation` and [`WatchPosition`], and suppresses
///   further deltas for that generation until a strictly newer subscription
///   generation arrives (matching [`RemoteReplica::invalidate`](super::RemoteReplica::invalidate) and
///   [`RemoteReplica::begin_request`](super::RemoteReplica::begin_request)).
pub struct BoundedWatchQueue<Sc>
where
    Sc: PresenceSchema,
{
    capacity: usize,
    events: VecDeque<WireWatchEvent<Sc>>,
    state: QueueState,
    latest_generation: u64,
    latest_position: WatchPosition,
    dropped_events: u64,
    stale_events_ignored: u64,
}

impl<Sc> BoundedWatchQueue<Sc>
where
    Sc: PresenceSchema,
{
    /// Creates an empty bounded queue holding at most `capacity` events.
    ///
    /// A capacity of `0` always overflows on pushes and forces `SlowConsumer`
    /// resyncs.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            events: VecDeque::with_capacity(capacity.min(64)),
            state: QueueState::Empty,
            latest_generation: 0,
            latest_position: WatchPosition::default(),
            dropped_events: 0,
            stale_events_ignored: 0,
        }
    }

    /// Returns the configured maximum number of queued events.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns the number of events currently buffered (excluding a pending
    /// synthetic `SlowConsumer` notification).
    #[must_use]
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Returns `true` when there is neither a buffered event nor a pending
    /// overflow notification ready to pop.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty() && self.state != QueueState::OverflowPending
    }

    /// Returns `true` when the active generation has overflowed or been
    /// invalidated and requires a strictly newer subscription generation to
    /// resume normal delivery.
    #[must_use]
    pub const fn is_overflowed(&self) -> bool {
        matches!(
            self.state,
            QueueState::OverflowPending | QueueState::Invalidated
        )
    }

    /// Returns the cumulative count of events dropped due to overflow or
    /// supersession by a newer generation.
    #[must_use]
    pub const fn dropped_events(&self) -> u64 {
        self.dropped_events
    }

    /// Returns the cumulative count of stale events ignored without mutating
    /// queued state.
    #[must_use]
    pub const fn stale_events_ignored(&self) -> u64 {
        self.stale_events_ignored
    }

    /// Enqueues an outbound [`WireWatchEvent`], rejecting stale generations
    /// and same-generation duplicate/delayed baselines before mutating queue
    /// state, and collapsing overflow into [`ResyncReason::SlowConsumer`] when
    /// capacity would be exceeded.
    pub fn push(&mut self, event: WireWatchEvent<Sc>) -> QueuePushOutcome {
        let generation = event.generation();
        let pos = event_position(&event);

        // 1. Reject delayed events from superseded subscription generations
        // before mutating any queue state.
        if self.state != QueueState::Empty && generation < self.latest_generation {
            self.stale_events_ignored = self.stale_events_ignored.saturating_add(1);
            return QueuePushOutcome::StaleIgnored;
        }

        // 2. First event or strictly newer subscription generation supersedes
        // any buffered events from earlier generations.
        if self.state == QueueState::Empty || generation > self.latest_generation {
            self.dropped_events = self.dropped_events.saturating_add(self.events.len() as u64);
            self.events.clear();
            self.latest_generation = generation;
            self.latest_position = pos;

            if self.capacity == 0 {
                self.state = QueueState::OverflowPending;
                self.dropped_events = self.dropped_events.saturating_add(1);
                return QueuePushOutcome::Overflowed;
            }

            self.state = match event {
                WireWatchEvent::Baseline(..) | WireWatchEvent::Delta(..) => QueueState::Active,
                WireWatchEvent::ResyncRequired { .. } => QueueState::Invalidated,
            };
            self.events.push_back(event);
            return QueuePushOutcome::Enqueued;
        }

        // 3. Same generation (`generation == self.latest_generation`).
        match event {
            WireWatchEvent::Baseline(..) => {
                // Once a generation has already started (Active) or been
                // invalidated (OverflowPending / Invalidated), a baseline from
                // the same generation is always stale: recovery requires a
                // strictly newer subscription generation.
                self.stale_events_ignored = self.stale_events_ignored.saturating_add(1);
                QueuePushOutcome::StaleIgnored
            }
            WireWatchEvent::ResyncRequired { .. } => {
                // Already invalidated in this generation -> preserve the
                // original pending resync rather than overwriting it.
                if self.state == QueueState::Invalidated {
                    self.stale_events_ignored = self.stale_events_ignored.saturating_add(1);
                    return QueuePushOutcome::StaleIgnored;
                }
                if pos.epoch == self.latest_position.epoch
                    && pos.view == self.latest_position.view
                    && pos.sequence < self.latest_position.sequence
                {
                    self.stale_events_ignored = self.stale_events_ignored.saturating_add(1);
                    return QueuePushOutcome::StaleIgnored;
                }

                self.latest_position = pos;
                self.dropped_events = self.dropped_events.saturating_add(self.events.len() as u64);
                self.events.clear();
                if self.capacity == 0 {
                    self.state = QueueState::OverflowPending;
                    return QueuePushOutcome::Overflowed;
                }
                self.state = QueueState::Invalidated;
                self.events.push_back(event);
                QueuePushOutcome::Enqueued
            }
            WireWatchEvent::Delta(..) => {
                if pos.epoch == self.latest_position.epoch
                    && pos.view == self.latest_position.view
                    && pos.sequence < self.latest_position.sequence
                {
                    self.stale_events_ignored = self.stale_events_ignored.saturating_add(1);
                    return QueuePushOutcome::StaleIgnored;
                }

                if pos.epoch != self.latest_position.epoch
                    || pos.view != self.latest_position.view
                    || pos.sequence >= self.latest_position.sequence
                {
                    self.latest_position = pos;
                }

                if self.state != QueueState::Active {
                    self.dropped_events = self.dropped_events.saturating_add(1);
                    return QueuePushOutcome::Overflowed;
                }

                if self.events.len() >= self.capacity {
                    self.dropped_events = self
                        .dropped_events
                        .saturating_add(self.events.len() as u64 + 1);
                    self.events.clear();
                    self.state = QueueState::OverflowPending;
                    return QueuePushOutcome::Overflowed;
                }

                self.events.push_back(event);
                QueuePushOutcome::Enqueued
            }
        }
    }

    /// Pops the next outbound event for the subscriber.
    ///
    /// When the queue has overflowed, pops a single
    /// `WireWatchEvent::ResyncRequired { reason: ResyncReason::SlowConsumer, .. }`
    /// and transitions to invalidated state until a strictly newer subscription
    /// generation is pushed.
    pub fn pop(&mut self) -> Option<WireWatchEvent<Sc>> {
        if self.state == QueueState::OverflowPending {
            self.state = QueueState::Invalidated;
            return Some(WireWatchEvent::ResyncRequired {
                generation: self.latest_generation,
                reason: ResyncReason::SlowConsumer,
                current_position: self.latest_position,
            });
        }
        self.events.pop_front()
    }

    /// Clears all buffered events and resets generation and overflow tracking.
    pub fn clear(&mut self) {
        self.events.clear();
        self.state = QueueState::Empty;
        self.latest_generation = 0;
        self.latest_position = WatchPosition::default();
    }
}

const fn event_position<Sc: PresenceSchema>(event: &WireWatchEvent<Sc>) -> WatchPosition {
    match event {
        WireWatchEvent::Baseline(baseline) => baseline.position,
        WireWatchEvent::Delta(batch) => batch.to,
        WireWatchEvent::ResyncRequired {
            current_position, ..
        } => *current_position,
    }
}

impl<Sc> Clone for BoundedWatchQueue<Sc>
where
    Sc: PresenceSchema,
{
    fn clone(&self) -> Self {
        Self {
            capacity: self.capacity,
            events: self.events.clone(),
            state: self.state,
            latest_generation: self.latest_generation,
            latest_position: self.latest_position,
            dropped_events: self.dropped_events,
            stale_events_ignored: self.stale_events_ignored,
        }
    }
}

impl<Sc> Debug for BoundedWatchQueue<Sc>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoundedWatchQueue")
            .field("capacity", &self.capacity)
            .field("events", &self.events.len())
            .field("state", &self.state)
            .field("latest_generation", &self.latest_generation)
            .field("latest_position", &self.latest_position)
            .field("dropped_events", &self.dropped_events)
            .field("stale_events_ignored", &self.stale_events_ignored)
            .finish()
    }
}
